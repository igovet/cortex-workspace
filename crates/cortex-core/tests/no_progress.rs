//! The no-progress guard of failed runtime verification, on the production SQLite
//! writer. The failure payloads copy the shape recorded by the incident store: three
//! failed verifications of one gate command on an unchanged checkout digest, each with
//! a different `failure_key`.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{self, automatic, domain, no_progress, plan, waits},
    ownership::OwnerEpoch,
    workspace::{self, NativeExecutionPolicy},
    Store, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::Project;

fn start() -> (Project, Store, String) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        &s,
        "p",
        "owner",
        &json!({
            "protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"p","actorId":"owner",
            "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Review the external pull request","checkout":{"kind":"main"}}
        }),
    )
    .unwrap()
    .receipt;
    let start = json!({
        "protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],
        "ownerEpoch":null,"payload":{}
    });
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        Some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    let task = receipt["task"].as_str().unwrap().to_owned();
    (p, s, task)
}

fn test_plan() -> Value {
    json!({"tasks":[{"id":"work","role":"backend-dev","objective":"Correct the implementation",
        "dependencies":[],"scope":["src"]}],"verification":[["bash","dist/gate/verify.sh","--baseline"]]})
}

const GATE: [&str; 3] = ["bash", "dist/gate/verify.sh", "--baseline"];

fn failed(
    db: &Transaction<'_>,
    task: &str,
    n: i64,
    argv: &[&str],
    digest: &str,
    scenarios: Value,
) -> i64 {
    let revision = domain::task_tx(db, task).unwrap().1;
    lifecycle::event_tx(
        db,
        task,
        "VERIFICATION_FAILED",
        json!({"revision":revision,"failure_key":format!("{n:064x}"),
            "observed_checkout_digest":digest,"unresolved_commands":[argv],
            "failure_scenarios":scenarios,
            "checks":[{"argv":argv,"complete":true,"exit_code":1,"failure":null,"signal":null,
                "receipt_ref":format!("native-command:{n:064x}"),"revision":revision}]}),
    )
    .unwrap()
}

fn gate(db: &Transaction<'_>, task: &str, n: i64) -> bool {
    let id = failed(db, task, n, &GATE, &"1d7981ad".repeat(8), json!([]));
    no_progress::guard_tx(db, task, id).unwrap()
}

fn count(db: &Transaction<'_>, task: &str, kind: &str) -> i64 {
    db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
        (task, kind),
        |r| r.get(0),
    )
    .unwrap()
}

fn latest(db: &Transaction<'_>, task: &str, kind: &str) -> Value {
    let raw: String = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
            (task, kind),
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn owner(db: &Transaction<'_>, task: &str) -> OwnerEpoch {
    db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )
    .unwrap()
}

fn open_question(db: &Transaction<'_>, task: &str) -> String {
    db.query_row(
        "SELECT id FROM pending_questions WHERE task_id=? AND status='open'",
        [task],
        |r| r.get(0),
    )
    .unwrap()
}

/// The incident up to the guard: two failures of the gate, the second trips it and the
/// coordinator words the owner's question.
fn tripped(db: &Transaction<'_>, task: &str) -> String {
    assert!(!gate(db, task, 1), "the first failure replans as before");
    assert_eq!(count(db, task, no_progress::EVENT), 0);
    assert!(gate(db, task, 2));
    assert_eq!(domain::task_tx(db, task).unwrap().0, TaskState::Recovering);
    assert_eq!(
        support::coordinator_asks_for_recovery(db, task).unwrap(),
        TaskState::WaitingUser
    );
    open_question(db, task)
}

#[test]
fn a_repeating_gate_stops_after_the_second_failure_and_asks_the_owner() {
    let (_p, s, task) = start();
    s.write(|db| {
        let assignments = count(db, &task, "ASSIGNMENT_CREATED");
        let question = tripped(db, &task);
        assert_eq!(count(db, &task, "ASSIGNMENT_CREATED"), assignments);
        let recorded = latest(db, &task, no_progress::EVENT);
        assert_eq!(recorded["rule"], "same_state");
        assert_eq!(recorded["cycles"], 2);
        assert_eq!(
            recorded["commands"],
            json!(["bash dist/gate/verify.sh --baseline"])
        );
        assert_eq!(recorded["digest"], "1d7981ad".repeat(8));
        let asked = latest(db, &task, "USER_QUESTION_REQUESTED");
        assert_eq!(asked["question_id"], question);
        assert_eq!(
            asked["option_ids"],
            json!(["pause", "retry_once", "close_as_is"])
        );
        assert_eq!(asked["no_progress"]["rule"], "same_state");
        assert_eq!(asked["resume_state"], "PLANNING");
        assert_eq!(asked["owner_action"], "close_as_is");
        let options: Value = serde_json::from_str(&db.query_row(
            "SELECT options_json FROM pending_questions WHERE task_id=? AND status='open'",
            [&task],
            |r| r.get::<_, String>(0),
        )?)?;
        assert_eq!(options[0]["after"], "pause");
        assert_eq!(options[2]["action"], "close_as_is");
        assert_eq!(asked["option_details"][0]["label"], options[2]["label"]);
        // Nothing is owed: no plan, no worker and no coordinator turn until the owner answers.
        assert!(automatic::owed(db, &task)?.is_none());
        Ok(())
    })
    .unwrap();
}

#[test]
fn try_once_more_allows_exactly_one_more_cycle() {
    let (_p, s, task) = start();
    s.write(|db| {
        let question = tripped(db, &task);
        assert!(waits::answer_selected_tx(
            db,
            &task,
            &question,
            "Try once more",
            "text",
            None,
            Some(1)
        )?);
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        assert_eq!(count(db, &task, "NATIVE_COORDINATOR_RELAUNCH_REQUIRED"), 1);
        // The one more cycle: a fresh plan, then the same failure on the same project.
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "one-more",
            &support::with_goal(&test_plan()),
        )?;
        assert!(
            gate(db, &task, 3),
            "the repeat after the extra cycle stops again"
        );
        assert_eq!(latest(db, &task, no_progress::EVENT)["cycles"], 3);
        assert_eq!(count(db, &task, no_progress::EVENT), 2);
        assert_eq!(
            support::coordinator_asks_for_recovery(db, &task)?,
            TaskState::WaitingUser
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn pause_keeps_the_answer_and_a_later_failure_starts_a_new_window() {
    let (_p, s, task) = start();
    s.write(|db| {
        let question = tripped(db, &task);
        assert!(waits::answer_selected_tx(
            db,
            &task,
            &question,
            "Pause until something outside changes",
            "text",
            None,
            Some(0)
        )?);
        let who = owner(db, &task);
        domain::owner_pause_tx(db, &task, &who, "pause-after-answer", false, 0)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Paused);
        let version = domain::pause_version_tx(db, &task)?;
        domain::owner_pause_tx(db, &task, &who, "resume", true, version)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        // Resumed after something outside changed: the earlier failures no longer count.
        assert!(!gate(db, &task, 3));
        assert!(gate(db, &task, 4));
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_owner_message_or_a_changed_project_is_progress() {
    let (_p, s, task) = start();
    s.write(|db| {
        // A changed digest and another command set never trip the guard.
        let a = failed(db, &task, 1, &GATE, &"a".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, a)?);
        let b = failed(db, &task, 2, &["cargo", "test"], &"b".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, b)?);
        // The same command on a changed digest, twice, is a repair in progress.
        let c = failed(db, &task, 3, &["cargo", "test"], &"c".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, c)?);
        // Steering resets the window even for an identical state.
        let d = failed(db, &task, 4, &GATE, &"d".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, d)?);
        lifecycle::event_tx(
            db,
            &task,
            "USER_STEERING",
            json!({"text":"use the other branch"}),
        )?;
        let e = failed(db, &task, 5, &GATE, &"d".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, e)?);
        assert_eq!(count(db, &task, no_progress::EVENT), 0);
        assert_eq!(
            domain::task_tx(db, &task)?.0,
            TaskState::Planning,
            "the task keeps replanning"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn three_cycles_of_one_failure_stop_even_when_the_digest_keeps_changing() {
    let (_p, s, task) = start();
    s.write(|db| {
        // Only the task's own probe files change the digest: same commands, same scenarios.
        for n in 1..no_progress::MAX_CYCLES as i64 {
            let id = failed(db, &task, n, &GATE, &format!("{n:064}"), json!([]));
            assert!(!no_progress::guard_tx(db, &task, id)?);
        }
        let last = no_progress::MAX_CYCLES as i64;
        let id = failed(db, &task, last, &GATE, &format!("{last:064}"), json!([]));
        assert!(no_progress::guard_tx(db, &task, id)?);
        let recorded = latest(db, &task, no_progress::EVENT);
        assert_eq!(recorded["rule"], "cycle_cap");
        assert_eq!(
            recorded["digests"].as_array().unwrap().len(),
            no_progress::MAX_CYCLES
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_different_failing_scenario_each_cycle_is_a_repair_in_progress() {
    let (_p, s, task) = start();
    s.write(|db| {
        for n in 1..=4 {
            let id = failed(
                db,
                &task,
                n,
                &["cargo", "test"],
                &format!("{n:064}"),
                json!([format!("test t{n} :: boom")]),
            );
            assert!(!no_progress::guard_tx(db, &task, id)?, "cycle {n}");
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn the_consultation_may_word_the_question_but_never_retry_the_repeat() {
    let (_p, s, task) = start();
    s.write(|db| {
        assert!(!gate(db, &task, 1));
        assert!(gate(db, &task, 2));
        let who = owner(db, &task);
        let owed = automatic::owed(db, &task)?.expect("pending guard stop");
        assert!(owed.evidence["no_progress"].is_object());
        let automatic::ConsultationAdmission::Run(admission) =
            automatic::admit_consultation_tx(db, &task, owed.event)?
        else {
            panic!("not admitted");
        };
        let request = format!("stop:{}:{admission}", owed.event);
        let channel = channels::issue_tx(
            db,
            &task,
            &who,
            Principal::TechnicalRecovery {
                request: &request,
                action: "retry",
            },
        )?;
        channels::bind_session_tx(db, &channel, "fixture-coordinator")?;
        let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
        assert_eq!(
            channels::record_technical_recovery_tx(
                db,
                &identity,
                &channel.channel_id,
                &json!({"decision":"retry","reason":"Try the same plan again."}),
            )
            .unwrap_err()
            .code(),
            "technical_recovery_owner_decision_required"
        );
        Ok(())
    })
    .unwrap();
}

/// A failed check that carries no argv (a diagnosis or an outcome binding): its identity
/// is the check's name.
fn failed_named(db: &Transaction<'_>, task: &str, n: i64, name: &str, digest: &str) -> i64 {
    let revision = domain::task_tx(db, task).unwrap().1;
    lifecycle::event_tx(
        db,
        task,
        "VERIFICATION_FAILED",
        json!({"revision":revision,"failure_key":format!("{n:064x}"),
            "observed_checkout_digest":digest,
            "checks":[{"name":name,"kind":"outcome_binding","complete":true,"exit_code":1,
                "revision":revision}]}),
    )
    .unwrap()
}

#[test]
fn a_failing_check_without_argv_is_still_guarded_by_its_name() {
    let (_p, s, task) = start();
    s.write(|db| {
        let a = failed_named(db, &task, 1, "outcome-binding", &"e".repeat(64));
        assert!(!no_progress::guard_tx(db, &task, a)?);
        let b = failed_named(db, &task, 2, "outcome-binding", &"e".repeat(64));
        assert!(no_progress::guard_tx(db, &task, b)?);
        let recorded = latest(db, &task, no_progress::EVENT);
        assert_eq!(recorded["rule"], "same_state");
        assert_eq!(recorded["commands"], json!(["check:outcome-binding"]));
        Ok(())
    })
    .unwrap();
}

#[test]
fn two_alternating_failing_checks_trip_the_set_rule_whatever_the_digest_does() {
    let (_p, s, task) = start();
    s.write(|db| {
        let other = ["cargo", "test"];
        for n in 1..no_progress::MAX_SET_CYCLES as i64 {
            let argv: &[&str] = if n % 2 == 1 { &GATE } else { &other };
            let id = failed(db, &task, n, argv, &format!("{n:064}"), json!([]));
            assert!(!no_progress::guard_tx(db, &task, id)?, "cycle {n}");
        }
        let n = no_progress::MAX_SET_CYCLES as i64;
        let argv: &[&str] = if n % 2 == 1 { &GATE } else { &other };
        let id = failed(db, &task, n, argv, &format!("{n:064}"), json!([]));
        assert!(no_progress::guard_tx(db, &task, id)?);
        let recorded = latest(db, &task, no_progress::EVENT);
        assert_eq!(recorded["rule"], "set_cycle");
        assert_eq!(recorded["signatures"], 2);
        Ok(())
    })
    .unwrap();
}

#[test]
fn alternating_checks_on_an_unchanged_project_trip_the_same_state_rule() {
    let (_p, s, task) = start();
    s.write(|db| {
        let other = ["cargo", "test"];
        let digest = "9".repeat(64);
        let a = failed(db, &task, 1, &GATE, &digest, json!([]));
        assert!(!no_progress::guard_tx(db, &task, a)?);
        let b = failed(db, &task, 2, &other, &digest, json!([]));
        assert!(!no_progress::guard_tx(db, &task, b)?);
        let c = failed(db, &task, 3, &GATE, &digest, json!([]));
        assert!(no_progress::guard_tx(db, &task, c)?);
        assert_eq!(latest(db, &task, no_progress::EVENT)["rule"], "same_state");
        Ok(())
    })
    .unwrap();
}

/// An owner answer to some other question: `selected` is the chosen option index.
fn answer_other_question(
    db: &Transaction<'_>,
    task: &str,
    id: &str,
    options: Value,
    text: &str,
    selected: Option<i64>,
) {
    db.execute(
        "INSERT INTO pending_questions(id,task_id,assignment_ref,dedup_key,text,options_json,status,
            answer_text,answer_source,created_at,answered_at)
         VALUES (?,?,NULL,?,'Which branch?',?,'answered',?,'text','now','now')",
        (id, task, id, options.to_string(), text),
    )
    .unwrap();
    let mut payload = json!({"question_id":id,"answer_source":"text"});
    if let Some(selected) = selected {
        payload["selected_option_index"] = json!(selected);
    }
    lifecycle::event_tx(db, task, "USER_ANSWER_RECEIVED", payload).unwrap();
}

#[test]
fn an_option_answer_to_an_unrelated_question_does_not_reset_the_window() {
    let (_p, s, task) = start();
    s.write(|db| {
        let a = failed(db, &task, 1, &GATE, &"1".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, a)?);
        answer_other_question(db, &task, "q-branch", json!(["main", "dev"]), "dev", Some(1));
        let b = failed(db, &task, 2, &GATE, &"1".repeat(64), json!([]));
        assert!(
            no_progress::guard_tx(db, &task, b)?,
            "a plain choice changes nothing for the failing check"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_free_text_answer_is_new_steering_and_resets_the_window() {
    let (_p, s, task) = start();
    s.write(|db| {
        let a = failed(db, &task, 1, &GATE, &"1".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, a)?);
        answer_other_question(
            db,
            &task,
            "q-free",
            json!(["main", "dev"]),
            "Patch the lockfile first, then rerun the gate",
            None,
        );
        let b = failed(db, &task, 2, &GATE, &"1".repeat(64), json!([]));
        assert!(!no_progress::guard_tx(db, &task, b)?);
        Ok(())
    })
    .unwrap();
}

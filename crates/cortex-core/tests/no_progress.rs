//! The no-progress guard of failed runtime verification, on the production SQLite
//! writer. The failure payloads copy the shape recorded by the incident store: three
//! failed verifications of one gate command on an unchanged checkout digest, each with
//! a different `failure_key`.
mod support;
use cortex_core::{
    lifecycle::{self, automatic, domain, no_progress, plan},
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

fn change_strategy(db: &Transaction<'_>, task: &str) -> cortex_core::CoreResult<()> {
    support::coordinator_selects_strategy(
        db, task, "reassign",
        "Separate the baseline comparison from the implementation and assign the failing gate to QA.",
    )?;
    let selected = automatic::owed(db, task)?.unwrap();
    assert_eq!(selected.evidence["strategy"], "reassign");
    assert!(automatic::resume_tx(db, task, selected.event)?.is_some());
    assert_eq!(domain::task_tx(db, task)?.0, TaskState::Planning);
    Ok(())
}

fn tripped(db: &Transaction<'_>, task: &str) {
    assert!(!gate(db, task, 1), "the first failure replans as before");
    assert_eq!(count(db, task, no_progress::EVENT), 0);
    assert!(gate(db, task, 2));
    assert_eq!(domain::task_tx(db, task).unwrap().0, TaskState::Recovering);
    let pending = automatic::owed(db, task).unwrap().unwrap();
    assert_eq!(pending.evidence["strategy_owner"], "coordinator");
    let choices = pending.evidence["available_recovery_strategies"]
        .as_array()
        .unwrap();
    assert!(choices.contains(&json!("reassign")));
    assert!(!choices.contains(&json!("repair")));
    assert_eq!(count(db, task, "OWNER_ROUTING_QUESTION_REQUESTED"), 0);
    let open: i64 = db
        .query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open, 0, "no owner question");
}

#[test]
fn a_repeating_gate_allows_one_changed_strategy_then_pauses_without_an_owner_question() {
    let (_p, s, task) = start();
    s.write(|db| {
        let assignments = count(db, &task, "ASSIGNMENT_CREATED");
        tripped(db, &task);
        assert_eq!(count(db, &task, "ASSIGNMENT_CREATED"), assignments);
        let recorded = latest(db, &task, no_progress::EVENT);
        assert_eq!(recorded["rule"], "same_state");
        assert_eq!(recorded["cycles"], 2);
        assert_eq!(
            recorded["commands"],
            json!(["bash dist/gate/verify.sh --baseline"])
        );
        assert_eq!(recorded["digest"], "1d7981ad".repeat(8));
        let pending = automatic::owed(db, &task)?.unwrap();
        assert_eq!(pending.evidence["no_progress"], recorded);
        change_strategy(db, &task)?;
        assert!(gate(db, &task, 3));
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Paused);
        let report = latest(db, &task, "TASK_PAUSED_BY_RUNTIME");
        assert_eq!(report["evidence"]["details"]["no_progress"]["cycles"], 3);
        assert_eq!(report["reason"], no_progress::BLOCKER);
        assert!(
            report["tried"].to_string().contains("verification cycles"),
            "{report}"
        );
        assert_eq!(count(db, &task, "USER_QUESTION_REQUESTED"), 0);
        assert_eq!(count(db, &task, "OWNER_ROUTING_QUESTION_REQUESTED"), 0);
        assert_eq!(
            count(db, &task, "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED"),
            1
        );
        assert_eq!(count(db, &task, "VERIFICATION_PASSED"), 0);
        assert!(automatic::owed(db, &task)?.is_none());
        Ok(())
    })
    .unwrap();
}

/// A concrete free-text answer starts a new window. Two identical failures
/// still stop the new attempt.
#[test]
fn owner_input_renews_a_bounded_window() {
    let (_p, s, task) = start();
    s.write(|db| {
        tripped(db, &task);
        change_strategy(db, &task)?;
        answer_other_question(
            db,
            &task,
            "q-gate",
            json!([]),
            "The baseline has been restored.",
            None,
        );
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "one-more",
            &support::with_goal(&test_plan()),
        )?;
        assert!(!gate(db, &task, 3));
        assert!(gate(db, &task, 4));
        assert_eq!(latest(db, &task, no_progress::EVENT)["cycles"], 2);
        assert_eq!(count(db, &task, no_progress::EVENT), 2);
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
        assert_eq!(count(db, &task, "OWNER_ROUTING_QUESTION_REQUESTED"), 0);
        Ok(())
    })
    .unwrap();
}

/// The owner's message (steering) after the pause is new input: the earlier failures no
/// longer count.
#[test]
fn an_owner_message_after_exhaustion_starts_a_new_window() {
    let (_p, s, task) = start();
    s.write(|db| {
        tripped(db, &task);
        change_strategy(db, &task)?;
        assert!(gate(db, &task, 3));
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Paused);
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
            [&task],
            |r| {
                Ok(cortex_core::ownership::OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        let version = domain::pause_version_tx(db, &task)?;
        domain::owner_pause_tx(db, &task, &owner, "resume", true, version)?;
        lifecycle::event_tx(
            db,
            &task,
            "USER_STEERING",
            json!({"text":"the service is up now"}),
        )?;
        assert!(!gate(db, &task, 4));
        assert!(gate(db, &task, 5));
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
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
fn matching_command_text_requires_the_same_arguments_to_count_as_a_repeat() {
    let (_p, s, task) = start();
    s.write(|db| {
        let digest = "1d7981ad".repeat(8);
        let original = ["check", "one two"];
        let first = failed(db, &task, 1, &original, &digest, json!([]));
        for (index, argv) in [
            &["check", "one", "two"][..],
            &["check", "one two "],
            &["check", "one two", ""],
        ]
        .into_iter()
        .enumerate()
        {
            let id = failed(db, &task, index as i64 + 2, argv, &digest, json!([]));
            assert!(no_progress::detect(db, &task, id)?.is_none());
        }
        let last = failed(db, &task, 5, &original, &digest, json!([]));
        let evidence = no_progress::detect(db, &task, last)?.unwrap();
        assert_eq!(evidence["failures"], json!([first, last]));
        assert_eq!(evidence["commands"], json!(["check one two"]));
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
        answer_other_question(
            db,
            &task,
            "q-branch",
            json!(["main", "dev"]),
            "dev",
            Some(1),
        );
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

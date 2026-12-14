//! Fewer owner questions: a technical question the coordinator marked and
//! recommended is decided by the runtime and recorded; consents and product
//! decisions are still asked; several questions go out as one batch; an equivalent
//! pending question is never opened twice.
mod support;
use cortex_core::{
    lifecycle::{domain, skill_proposals, TaskMachine},
    workspace::{self, NativeExecutionPolicy},
    Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;

fn started() -> (Project, Store, String) {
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
        "payload":{"description":"Implement the change","checkout":{"kind":"main"}}}),
    )
    .unwrap()
    .receipt;
    let start = json!({"protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],"ownerEpoch":null,"payload":{}});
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

fn events(s: &Store, task: &str, kind: &str) -> Vec<Value> {
    s.read(|db| {
        let mut q = db.prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id",
        )?;
        let rows = q
            .query_map((task, kind), |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect())
    })
    .unwrap()
}

fn open_questions(s: &Store, task: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn planning(s: &Store, task: &str) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [task],
        )?;
        Ok(())
    })
    .unwrap();
}

fn ask(
    s: &Store,
    p: &Project,
    task: &str,
    key: &str,
    args: Value,
) -> cortex_core::CoreResult<Value> {
    s.write(|db| skill_proposals::request(db, &p.0, task, "coord", key, &args))
}

const TECH: &str = "Run the full Storybook suite before closing?";

#[test]
fn owner_takeover_recovers_only_committed_routing_decisions() {
    use cortex_core::{channels, lifecycle::question_routing as routing, ownership};

    for outcome in ["ask_owner", "retry", "interrupted"] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store).create("t", "goal", "old").unwrap();
        planning(&store, "t");
        let key = store
            .write(|db| {
                routing::stage(
                    db,
                    "t",
                    routing::Request {
                        kind: "integration",
                        facts: json!({}),
                        ordered_actions: &[("retry", "Retry"), ("keep_both", "Keep both")],
                        required_literals: vec![],
                        opening: json!({}),
                        retry: true,
                    },
                )?;
                let attempt = routing::begin(db, "t", &owner)?.unwrap();
                if outcome != "interrupted" {
                    let channel = channels::issue_tx(
                        db,
                        "t",
                        &owner,
                        channels::Principal::TechnicalRecovery {
                            request: &attempt.key,
                            action: attempt.action,
                        },
                    )?;
                    channels::bind_session_tx(db, &channel, "author")?;
                    let identity =
                        channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
                    let mut args = json!({"decision":outcome,"reason":"Integration interrupted"});
                    if outcome == "ask_owner" {
                        args["question"] = json!({
                            "text":"Which result should we keep?",
                            "options":[
                                {"action":"retry","label":"Retry integration"},
                                {"action":"keep_both","label":"Keep both results"}
                            ]
                        });
                    }
                    channels::record_technical_recovery_tx(
                        db,
                        &identity,
                        &channel.channel_id,
                        &args,
                    )?;
                }
                Ok(attempt.key)
            })
            .unwrap();
        drop(store);
        let store = project.open();
        store
            .write(|db| {
                let next = ownership::acquire_tx(db, "t", "new", Some(owner.epoch))?;
                assert!(!routing::admitted(db, "t", &key, "retry")?);
                let resumed = routing::begin(db, "t", &next)?;
                if outcome == "interrupted" {
                    let fresh = resumed.unwrap();
                    assert_ne!(fresh.key, key);
                    assert!(routing::admitted(db, "t", &fresh.key, "retry")?);
                } else {
                    assert!(resumed.is_none());
                    assert!(!routing::pending(db, "t")?);
                    if outcome == "retry" {
                        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
                    }
                }
                assert!(routing::begin(db, "t", &next)?.is_none());
                Ok(())
            })
            .unwrap();
        let opened = events(&store, "t", "USER_QUESTION_REQUESTED");
        if outcome == "ask_owner" {
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0]["technical_recovery_request"], key);
        } else {
            assert!(opened.is_empty());
        }
    }
}

fn tech_args() -> Value {
    json!({"question":TECH,"options":["Run the full suite","Skip it"],"recommended":2,"decision_kind":"technical"})
}

#[test]
fn a_recommended_technical_question_is_decided_and_recorded_not_asked() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let reply = ask(&s, &p, "t", "q1", tech_args()).unwrap();
    assert_eq!(reply["outcome"], "decided_by_runtime");
    assert_eq!(reply["decisions"][0]["answer"], "Skip it");
    assert_eq!(open_questions(&s, "t"), 0);
    s.read(|db| {
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    let recorded = events(&s, "t", skill_proposals::TECHNICAL_DECIDED);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["chosen"], "Skip it");
    assert_eq!(recorded[0]["chosen_position"], 2);
    assert_eq!(
        recorded[0]["reason"],
        "technical_decision_recommended_option"
    );
    assert_eq!(recorded[0]["automatic"], false);
    assert!(events(&s, "t", "USER_QUESTION_REQUESTED").is_empty());
}

#[test]
fn an_automatic_task_does_not_stop_for_a_technical_question() {
    let (p, s, task) = started();
    planning(&s, &task);
    let reply = ask(&s, &p, &task, "q1", tech_args()).unwrap();
    assert_eq!(reply["outcome"], "decided_by_runtime");
    assert_eq!(open_questions(&s, &task), 0);
    s.read(|db| {
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        events(&s, &task, skill_proposals::TECHNICAL_DECIDED)[0]["automatic"],
        true
    );
}

#[test]
fn consents_and_unmarked_questions_are_still_asked() {
    for (i, args) in [
        json!({"question":"Install the missing tool with sudo?","options":["Yes, use sudo","No"],"recommended":2,"decision_kind":"technical"}),
        json!({"question":"Удалить старые файлы проекта?","options":["Удалить","Оставить"],"recommended":2,"decision_kind":"technical"}),
        json!({"question":TECH,"options":["Run the full suite","Skip it"],"recommended":2}),
    ]
    .into_iter()
    .enumerate()
    {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s, "t");
        let reply = ask(&s, &p, "t", &format!("q{i}"), args).unwrap();
        assert_eq!(reply["state"], "WAITING_USER", "case {i}");
        assert_eq!(open_questions(&s, "t"), 1, "case {i}");
        assert!(events(&s, "t", skill_proposals::TECHNICAL_DECIDED).is_empty(), "case {i}");
    }
}

#[test]
fn open_questions_are_grouped_into_one_batch_and_only_technical_members_are_decided() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let reply = ask(&s, &p, "t", "q1", json!({"questions":[
        {"question":TECH,"options":["Run the full suite","Skip it"],"recommended":1,"decision_kind":"technical"},
        {"question":"Which design direction should we take?","options":["Compact","Spacious"],"recommended":1,"topic":"Design"},
        {"question":"Which tone should the text have?","options":["Formal","Friendly"],"recommended":2,"topic":"Tone"}
    ]}))
    .unwrap();
    assert_eq!(reply["state"], "WAITING_USER");
    assert_eq!(reply["question_ids"].as_array().unwrap().len(), 2);
    assert!(reply["batch_id"].is_string());
    assert_eq!(
        reply["decided_by_runtime"][0]["answer"],
        "Run the full suite"
    );
    assert_eq!(open_questions(&s, "t"), 2);
    assert_eq!(events(&s, "t", "QUESTION_BATCH_CREATED").len(), 1);
    assert_eq!(events(&s, "t", skill_proposals::TECHNICAL_DECIDED).len(), 1);
}

#[test]
fn an_equivalent_question_is_not_opened_while_one_is_pending() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let args = json!({"question":"Which design direction should we take?","options":["Compact","Spacious"],"recommended":1});
    ask(&s, &p, "t", "q1", args.clone()).unwrap();
    assert_eq!(open_questions(&s, "t"), 1);
    assert!(ask(&s, &p, "t", "q2", args).is_err());
    assert_eq!(open_questions(&s, "t"), 1);
}

/// Owner store 2026-12-11: the coordinator asked the owner whether to continue in
/// parts because the independent review left 506 required files uncovered. A process
/// question is refused back to its author with nothing opened or recorded; a genuine
/// owner decision with its declared category is asked.
#[test]
fn a_process_question_is_refused_and_a_genuine_owner_decision_is_asked() {
    use cortex_core::lifecycle::owner_gate;
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    for (key, question) in [
        (
            "coverage",
            "The independent review left 506 required files uncovered. Continue in parts or stop?",
        ),
        (
            "uncommitted",
            "Commit the uncommitted files before closing?",
        ),
        ("worktree", "Keep the worktree copy of the old attempt?"),
    ] {
        let args = json!({"question":question,"options":["Continue","Stop"],"recommended":1,
            "owner_decision_kind":"ambiguous_goal","why_only_owner":"The scope is unclear."});
        let refused = ask(&s, &p, "t", key, args).unwrap_err();
        assert_eq!(refused.code(), owner_gate::PROCESS_MATTER, "{question}");
    }
    // The tool boundary also requires the declared category.
    let undeclared = json!({"question":"Which tier first?","options":["Monthly","Yearly"]});
    assert_eq!(
        owner_gate::require_request(&undeclared).unwrap_err().code(),
        owner_gate::KIND_REQUIRED
    );
    assert_eq!(open_questions(&s, "t"), 0);
    assert!(events(&s, "t", "USER_QUESTION_REQUESTED").is_empty());
    let genuine = json!({"question":"Which subscription tier should the pricing page lead with?",
        "options":["Monthly","Yearly"],"recommended":2,
        "owner_decision_kind":"product_choice","why_only_owner":"Pricing emphasis is a product choice."});
    owner_gate::require_request(&genuine).unwrap();
    let reply = ask(&s, &p, "t", "genuine", genuine).unwrap();
    assert_eq!(reply["state"], "WAITING_USER", "{reply}");
    assert_eq!(open_questions(&s, "t"), 1);
}

#[test]
fn recovery_cards_are_refused_before_wait_but_owner_recovery_decisions_wait() {
    use cortex_core::lifecycle::owner_gate;
    for (i, question) in [
        "Как продолжить работу после остановки?",
        "Продолжить сейчас уже выбранным вами способом?",
        "How should the task continue after the stop?",
    ]
    .into_iter()
    .enumerate()
    {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s, "t");
        let args = json!({"question":question,"options":[{"label":"Retry now"},{"label":"Make a different plan"},{"label":"Retry later"}],"recommended":2,"owner_decision_kind":"ambiguous_goal","why_only_owner":"The task stopped."});
        assert_eq!(
            ask(&s, &p, "t", &format!("recovery{i}"), args)
                .unwrap_err()
                .code(),
            owner_gate::PROCESS_MATTER
        );
        assert_eq!(open_questions(&s, "t"), 0);
        assert!(events(&s, "t", "USER_QUESTION_REQUESTED").is_empty());
        s.read(|db| {
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
            Ok(())
        })
        .unwrap();
    }
    for (i, (question, kind)) in [
        (
            "Should the product retry recovery after a network failure?",
            "product_choice",
        ),
        ("May I access the recovery account?", "access"),
        ("Is it safe to restart the recovery system?", "legal_safety"),
    ]
    .into_iter()
    .enumerate()
    {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s, "t");
        let args = json!({"question":question,"options":["Retry now","Do not retry"],"recommended":2,"owner_decision_kind":kind,"why_only_owner":"Only the owner can decide."});
        owner_gate::require_request(&args).unwrap();
        let reply = ask(&s, &p, "t", &format!("owner{i}"), args).unwrap();
        assert_eq!(reply["state"], "WAITING_USER");
        assert_eq!(open_questions(&s, "t"), 1);
    }
}

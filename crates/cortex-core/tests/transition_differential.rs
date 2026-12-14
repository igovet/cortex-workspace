//! Replay the inputs exported by TLC against the real Rust decisions.
//! Regenerate with docs/project/spec/check.sh --write after reviewing the model.
//! Expected results come exclusively from TLC, never from this test.
use cortex_core::lifecycle::{
    transition::{
        question::RestartDecision,
        reconcile_node_review,
        worker_retry::{reconcile_action, ActionDecision, RetrySnapshot, WorkerCommand},
        ReviewAssignment, ReviewCommand, ReviewEvent, ReviewSnapshot, ReviewStatus, Supersession,
    },
    waits,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn rows(table: &str, inputs: usize, columns: usize, count: usize) -> Vec<Vec<&str>> {
    let rows: Vec<_> = table
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .collect();
    let mut keys = BTreeSet::new();
    for row in &rows {
        assert_eq!(row.len(), columns, "{row:?}");
        assert!(keys.insert(&row[..inputs]), "duplicate TLC input {row:?}");
    }
    assert_eq!(keys.len(), count, "incomplete reference relation");
    rows
}

fn flag(s: &str) -> bool {
    match s {
        "TRUE" => true,
        "FALSE" => false,
        _ => panic!("unexpected boolean {s}"),
    }
}

fn packet(node: &str, bound: bool) -> ReviewAssignment {
    ReviewAssignment {
        node: node.into(),
        status: if bound {
            ReviewStatus::Running
        } else {
            ReviewStatus::Pending
        },
        assigned: bound,
        has_result: false,
    }
}

#[test]
fn tlc_review_commands() {
    let table = include_str!("../../../docs/project/spec/ReviewTransition.tsv");
    for r in rows(table, 8, 13, 256) {
        let mut state = ReviewSnapshot::default();
        for (i, node) in ["1", "2"].into_iter().enumerate() {
            if flag(r[i]) {
                state.reviews.push(packet(node, false));
            }
            if flag(r[2 + i]) {
                state.reviews.push(packet(node, true));
            }
        }
        let event = ReviewEvent::ScopeObserved {
            node: r[4].into(),
            parallel: flag(r[5]),
            has_paths: flag(r[6]),
        };
        if r[7] == "1" {
            // Derive replay input from the commands actually applied on pass 0.
            for command in reconcile_node_review(&state, event.clone()) {
                match command {
                    ReviewCommand::Supersede { node, .. } => {
                        state.reviews.retain(|row| row.node != node)
                    }
                    ReviewCommand::Queue { node } => state.reviews.push(packet(&node, false)),
                }
            }
        } else {
            assert_eq!(r[7], "0");
        }
        let mut expected = Vec::new();
        for (i, node) in ["1", "2"].into_iter().enumerate() {
            if flag(r[8 + i]) {
                expected.push(ReviewCommand::Supersede {
                    node: node.into(),
                    replacement: (r[10] != "0").then(|| r[10].to_owned()),
                    reason: match r[11] {
                        "bound" => Supersession::ReviewAlreadyBound,
                        "scope" => Supersession::ScopeChanged,
                        "final" => Supersession::FinalReview,
                        _ => panic!("missing supersession reason {r:?}"),
                    },
                });
            }
        }
        if flag(r[12]) {
            expected.push(ReviewCommand::Queue { node: r[4].into() });
        }
        assert_eq!(reconcile_node_review(&state, event), expected, "{r:?}");
    }
}

// Exercise the public store adapter so visibility and restart share the exact
// same verdict, including replacement and group-member identity checks.
fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE runtime_tasks(task_id,revision,state);
        CREATE TABLE task_owners(task_id,epoch);
        CREATE TABLE task_stopped(task_id);
        CREATE TABLE runtime_nodes(task_id,revision,node_id,status,result_json,assignment_ref);
        CREATE TABLE delegation_provisioning(task_id,idempotency_key,attempt_id,channel_id,engine_session_ref,status);
        CREATE TABLE pending_questions(task_id,id,assignment_ref,status);
        CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,actor,type,payload_json);
        INSERT INTO runtime_tasks VALUES('t',1,'EXECUTING');
        INSERT INTO task_owners VALUES('t',1);
        INSERT INTO runtime_nodes VALUES('t',1,'n','running',NULL,'a');
        INSERT INTO delegation_provisioning VALUES('t','a','x','c','s','terminated');").unwrap();
    db
}

fn verdict(db: &Connection, w: &Value, sibling: &str) -> (&'static str, &'static str) {
    use RestartDecision::*;
    let decision = waits::restart_question_decision(db, w).unwrap();
    let mut snapshot = RetrySnapshot::default();
    snapshot.observe("a", "x", decision);
    snapshot.observe(
        "a",
        "x",
        match sibling {
            "wait" => WaitForOwner,
            "ready" => Answered,
            "ignore" => NotRestart,
            _ => panic!("unknown sibling {sibling}"),
        },
    );
    let question = match decision {
        NotRestart => "ordinary",
        Replaced => "replaced",
        Superseded => "superseded",
        WaitForOwner => "wait",
        Answered => "answered",
        Rebindable { answered: true } => "ready",
        Rebindable { answered: false } => "open",
    };
    let command = match snapshot.reconcile_stopped_worker("a", "x") {
        WorkerCommand::WaitForOwner => "wait",
        WorkerCommand::RecoverAnswered => "recover",
        WorkerCommand::RetryLost => "retry",
    };
    (question, command)
}

#[test]
fn tlc_restart_questions_and_answers() {
    let table = include_str!("../../../docs/project/spec/RestartTransition.tsv");
    let db = fixture();
    for r in rows(table, 7, 11, 847) {
        db.execute_batch("DELETE FROM pending_questions; DELETE FROM runtime_events;
            INSERT INTO runtime_events VALUES (1,'t','runtime','WORKER_WAIT_CHANGED','{\"wait_id\":\"w\"}');").unwrap();
        if flag(r[2]) {
            db.execute_batch("INSERT INTO runtime_events VALUES (2,'t','runtime','ASSIGNMENT_CREATED','{\"revision\":1,\"node\":\"n\",\"assignment_ref\":\"replacement\"}');
                INSERT INTO runtime_events VALUES (3,'t','runtime','WORKER_COMPLETED','{\"assignment_ref\":\"replacement\",\"result\":{}}');").unwrap();
        }
        db.execute(
            "UPDATE runtime_nodes SET status=?",
            [if r[0] == "recovering" {
                "pending"
            } else {
                "running"
            }],
        )
        .unwrap();
        let mut questions = Vec::new();
        for (i, status) in r[3..5].iter().copied().enumerate() {
            if status == "absent" {
                continue;
            }
            let id = (i + 1).to_string();
            db.execute(
                "INSERT INTO pending_questions VALUES('t',?,'a',?)",
                (&id, status),
            )
            .unwrap();
            questions.push(json!({"question_id":id}));
        }
        let wait = json!({"kind":"question","question_id":"1","questions":questions,"wait_id":"w",
            "task_id":"t","revision":1,"node_id":"n","assignment_ref":"a","attempt_id":"x",
            "owner_epoch":if flag(r[1]) {1} else {2},"channel_id":if r[0]=="mismatch" {"stale"} else {"c"},
            "engine_session_ref":"s","status":"orphaned","continuation_required":r[0]!="ordinary",
            "reason":"native_session_lost"});
        let mut sibling = r[5];
        assert_eq!(verdict(&db, &wait, sibling), (r[7], r[8]), "before {r:?}");
        // Recreate the retry snapshot from persisted answers on the second
        // restart. No in-memory question state from the first pass survives.
        match r[6] {
            "0" => {}
            "1" | "2" => assert_eq!(
                db.execute(
                    "UPDATE pending_questions SET status='answered' WHERE id=? AND status='open'",
                    [r[6]]
                )
                .unwrap(),
                1
            ),
            "3" => {
                assert_eq!(sibling, "wait");
                sibling = "ready";
            }
            _ => panic!("unexpected event {r:?}"),
        }
        assert_eq!(verdict(&db, &wait, sibling), (r[9], r[10]), "after {r:?}");
    }
}

#[test]
fn tlc_receipt_actions() {
    let table = include_str!("../../../docs/project/spec/ReceiptTransition.tsv");
    for r in rows(table, 6, 7, 736) {
        let class = if flag(r[1]) {
            "runtime_restart"
        } else {
            "worker_lost"
        };
        let mut receipt =
            json!({"complete":flag(r[2]),"settled":flag(r[3]),"outcome_unknown":flag(r[4])});
        let facts = match r[5] {
            "plain" => json!({}),
            "exit" => json!({"exit_code":1}),
            "timeout" => json!({"failure":"timeout"}),
            "runtimeStop" => json!({"failure":"runtime_stopped","exit_code":null}),
            "stopUnknown" => {
                json!({"failure":"runtime_stopped","outcome":"unknown","exit_code":null})
            }
            "unknown" => json!({"outcome":"unknown"}),
            "unknownExit" => json!({"outcome":"unknown","exit_code":1}),
            "neverLaunched" => json!({"outcome":"not_started","launched":false}),
            "contradictedLaunch" => json!({"outcome":"not_started","launched":true}),
            "gone" => json!({"outcome":"unknown","settlement_evidence":"previous_boot"}),
            "supervisor" => {
                json!({"outcome":"unknown","settlement_evidence":"supervisor_finished"})
            }
            "readOnlyGone" => {
                json!({"outcome":"unknown","settlement_evidence":"supervisor_gone_pid_namespace"})
            }
            "explicitFailure" => json!({"failure":"command_outcome_unknown"}),
            "reverify" => json!({"settled_by":"runtime_reverify"}),
            shape @ ("matched" | "wrongId" | "unsettledReply" | "unknownReply") => json!({
                "tool_call_ref":"command",
                "reply":{"isError":false,"structuredContent":{
                    "tool_call_ref":if shape=="wrongId" {"other"} else {"command"},
                    "settled":shape!="unsettledReply","complete":true,"outcome_unknown":shape=="unknownReply","exit_code":0
                }}
            }),
            _ => panic!("unknown shape {r:?}"),
        };
        receipt
            .as_object_mut()
            .unwrap()
            .extend(facts.as_object().unwrap().clone());
        let expected = match r[6] {
            "known" => ActionDecision::Known,
            "block" => ActionDecision::BlockUnknown,
            "reverify" => ActionDecision::Reverify,
            _ => panic!("unknown action {r:?}"),
        };
        assert_eq!(reconcile_action(class, r[0], &receipt), expected, "{r:?}");
    }
}

//! Owner-stop idleness, runtime-created node routing, review independence, a
//! reviewer's failed-check finding and coordinator synthesis, on real
//! format-12 SQLite transactions.
mod support;
use cortex_core::{
    lifecycle::{self, completion::*, domain::*, plan, reconciliation, review, *},
    ownership::OwnerEpoch,
    ports::{CommandObservation, ProcessObservation},
    scheduler::{self, SchedulingPolicy},
    CoreResult, Store, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;

fn evidence() -> EvidenceSnapshot {
    EvidenceSnapshot {
        project_digest: Some("b".repeat(64)),
        head: Some("head".into()),
        ..Default::default()
    }
}
fn state(s: &Store) -> String {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}
fn bind(db: &Transaction<'_>, node: &str, a: &str, attempt: &str, channel: &str) -> CoreResult<()> {
    db.execute("UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE task_id='t' AND node_id=?", (a, node))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-backend-dev','ready','ready',?,?,1,'now','now')", (a, attempt, channel, format!("es-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,1,'now')", (channel, attempt))?;
    Ok(())
}
fn publish(db: &Transaction<'_>, a: &str, report: &str) -> CoreResult<()> {
    db.execute(
        "INSERT INTO reports VALUES (?,'t','report',?,'now')",
        (report, format!("{report}.md")),
    )?;
    db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
        VALUES ('t','worker_result',?,?,?,'runtime','now')", (a, format!("result:{a}"), json!({"report_ref":report}).to_string()))?;
    Ok(())
}
fn release_worker(db: &Transaction<'_>, a: &str) -> CoreResult<()> {
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated',updated_at='now' WHERE task_id='t' AND idempotency_key=?",
        [a],
    )?;
    event_tx(db, "t", "WORKER_RELEASED", json!({"assignment_ref":a}))?;
    Ok(())
}
fn routed(db: &Transaction<'_>, node: &str, a: &str, model: &str, warning: bool) -> CoreResult<()> {
    let mut decision = json!({});
    if warning {
        decision["independence"] = json!({"status":"warning","warning":"same model"});
    }
    event_tx(
        db,
        "t",
        "NATIVE_ROUTE_SELECTED",
        json!({"assignment_ref":a,"node":node,"revision":1,"route_engine":"codex","model":model,"decision":decision}),
    )?;
    Ok(())
}

struct AllowClaims;
impl SchedulingPolicy for AllowClaims {
    fn may_claim(&self, _db: &Transaction<'_>, _task: &str, _node: &str) -> CoreResult<bool> {
        Ok(true)
    }
}

#[test]
fn failed_non_review_specialist_handoff_keeps_exact_blocker_for_coordinator() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'build','worker-backend-dev',?,'[]','[\"src\"]','execution','failed','a1',?)",
            (
                "Implement the backend change",
                json!({
                    "report_ref":"report-build-1",
                    "summary":"The provider refused the required deployment permission.",
                    "blocker":"owner approval is required for deployment"
                })
                .to_string(),
            ),
        )?;
        assert!(return_to_coordinator_tx(db, "t", "worker_failed")?);
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='RETURNED_TO_COORDINATOR' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        let payload: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(payload["reason"], "worker_failed");
        assert_eq!(payload["handoff"]["role"], "worker-backend-dev");
        assert_eq!(payload["handoff"]["report_ref"], "report-build-1");
        assert_eq!(
            payload["handoff"]["blocker"],
            "owner approval is required for deployment"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn worker_local_handoff_preserves_sibling_progress_and_old_revision() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',0,'historical','worker-backend-dev','Historical','[]','[]','execution','running','old-a',NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'failed-worker','worker-backend-dev','Failed','[]','[]','execution','failed','a1',NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'independent','worker-frontend-dev','Independent','[]','[]','execution','running','a2',NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'blocked','worker-backend-dev','Blocked','[\"failed-worker\"]','[]','execution','pending',NULL,NULL)", [])?;
        let handoff = || return_to_coordinator_for_tx(db, "t", "worker_failed", Some("failed-worker"), Value::Null);
        for status in ["running", "pending"] {
            db.execute("UPDATE runtime_nodes SET status=? WHERE node_id='independent'", [status])?;
            assert!(!handoff()?);
            assert_eq!(task_tx(db,"t")?.0,TaskState::Executing);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('LIVE_ASSIGNMENTS_CANCELLED','RETURNED_TO_COORDINATOR')",[],|row| row.get::<_,i64>(0))?,0);
            assert_eq!(db.query_row("SELECT status FROM runtime_nodes WHERE node_id='independent'",[],|row| row.get::<_,String>(0))?,status);
        }
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='independent'", [])?;
        assert!(handoff()?);
        assert_eq!(task_tx(db,"t")?.0,TaskState::Recovering);
        for (node,status) in [("failed-worker","failed"),("independent","completed"),("historical","running"),("blocked","cancelled")] {
            assert_eq!(db.query_row("SELECT status FROM runtime_nodes WHERE node_id=?",[node],|row| row.get::<_,String>(0))?,status);
        }
        let payload: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='LIVE_ASSIGNMENTS_CANCELLED' ORDER BY id DESC LIMIT 1", [], |r| r.get(0))?;
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["assignment_refs"],json!([]));
        assert_eq!(payload["nodes"],json!([{"revision":1,"node_id":"blocked","assignment_ref":null,"previous_status":"pending","reason":"returned_to_coordinator"}]));
        assert_eq!(db.query_row("SELECT json_extract(payload_json,'$.handoff.assignment_ref') FROM runtime_events WHERE type='RETURNED_TO_COORDINATOR'",[],|row|row.get::<_,String>(0))?,"a1");
        Ok(())
    }).unwrap();
}

/// A one-node plan whose node carries explicit routing fields, already executed.
fn executed() -> (Project, Store, EvidenceSnapshot, OwnerEpoch) {
    executed_with_complexity("high")
}
fn executed_with_complexity(complexity: &str) -> (Project, Store, EvidenceSnapshot, OwnerEpoch) {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let mut e = evidence();
    e.artifacts.insert("r".into(), "f".repeat(64));
    let mut plan = json!({"tasks":[{"id":"n","role":"backend-dev","objective":"Work","dependencies":[],"scope":["src"],
        "complexity":complexity,"work_kind":"debugging","provider":"codex-acp","model":"gpt-x","model_reason":"hard"}],
        "verification":[["cargo","test"]]});
    if complexity == "low" {
        plan["outcomes"] = json!([{"id":"goal","statement":"Complete work"}]);
        plan["tasks"][0]["delivers"] = json!(["goal"]);
    }
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'", [plan.to_string()])?;
        if complexity == "low" {
            let strategy = cortex_core::strategy::select_plan(db, "t", &plan)?;
            assert_eq!(strategy["mode"], "fast");
            event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":1,"plan":plan,"strategy":strategy}))?;
        }
        execution_baseline_tx(db, "t", &EvidenceSnapshot { project_digest: Some("a".repeat(64)), ignored_digest: Some("i".repeat(64)), ..Default::default() })?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        bind(db, "n", "a", "xa", "c")?;
        publish(db, "a", "r")?;
        record_result_tx(db, "t", "a", &json!({"report_ref":"r","summary":"done","checks":[]}), &e)?;
        routed(db, "n", "a", "gpt-x", false)?;
        add_review_tx(db, "t", &e)
    })
    .unwrap();
    (p, s, e, owner)
}
fn submit_review(s: &Store, e: &mut EvidenceSnapshot, result: Value) -> CoreResult<()> {
    e.artifacts.insert("review".into(), "e".repeat(64));
    let e: &EvidenceSnapshot = e;
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", e)?;
        publish(db, "ar", "review")?;
        record_result_tx(db, "t", "ar", &result, e)
    })
}
fn plan_json(s: &Store) -> Value {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get::<_, String>(0),
        )?)
    })
    .map(|p| serde_json::from_str(&p).unwrap())
    .unwrap()
}

#[test]
fn review_and_fix_nodes_are_routed_with_stored_fields_not_defaults() {
    let (_p, s, mut e, _o) = executed();
    assert_eq!(
        plan::node_routing(&plan_json(&s), "_review_1"),
        json!({"work_kind":"review","complexity":"high"})
    );
    submit_review(
        &s,
        &mut e,
        json!({"report_ref":"review","summary":"Needs work","checks":[],"verdict":"REQUEST_CHANGES",
        "findings":[{"node":"n","cross_cutting":false,"files":["src/a.rs"],"fix":"Handle empty"}]}),
    )
    .unwrap();
    s.write(|db| {
        release_worker(db, "a")?;
        release_worker(db, "ar")?;
        review::advance_tx(db, "t")?;
        let packet = support::authorize_review_repair(db, "t")?;
        assert_eq!(
            packet["assignments"],
            json!([{"node":"n","files":["src/a.rs"]}])
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        plan::node_routing(&plan_json(&s), "_fix_1_n"),
        json!({"complexity":"high","work_kind":"debugging","provider":"codex-acp","model":"gpt-x","model_reason":"hard","competencies":["backend"],
            "competency_decision_source":"runtime_review_repair"})
    );
    assert_eq!(state(&s), "EXECUTING");
    s.write(|db| {
        db.execute(
            "INSERT INTO runtime_nodes VALUES
             ('t',1,'_review_2','worker-code-reviewer','Review','[\"_fix_1_n\"]',
              '[\"**\"]','review','pending',NULL,NULL)",
            [],
        )?;
        let packet = cortex_core::lifecycle::reconciliation::review_packet_tx(
            db,
            "t",
            "_review_2",
            None,
            None,
            &Default::default(),
        )?;
        let decisions = packet["competency_decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["node"], "_fix_1_n");
        assert_eq!(decisions[0]["role"], "worker-general");
        assert_eq!(decisions[0]["competencies"], json!(["backend"]));
        assert_eq!(decisions[0]["source"], "runtime_review_repair");
        Ok(())
    })
    .unwrap();
}

#[test]
fn completed_block_routes_exact_findings_without_granting_a_repair() {
    use cortex_core::lifecycle::automatic;
    let (_p, store, mut snapshot, _owner) = executed();
    let finding =
        json!({"node":"n","cross_cutting":false,"files":["src/a.rs"],"fix":"Handle empty input."});
    submit_review(
        &store,
        &mut snapshot,
        json!({
            "report_ref":"review","summary":"A regression blocks delivery","checks":[],
            "verdict":"BLOCK","findings":[finding]
        }),
    )
    .unwrap();
    store
        .write(|db| {
            release_worker(db, "a")?;
            release_worker(db, "ar")?;
            review::advance_tx(db, "t")?;
            let owed = automatic::owed(db, "t")?.expect("blocked review");
            assert_eq!(owed.evidence["reason"], "review_blocked");
            assert_eq!(owed.evidence["strategy_owner"], "coordinator");
            let packet = &owed.evidence["review_recovery"];
            assert_eq!(packet["revision"], 1);
            assert_eq!(packet["review"], "_review_1");
            assert_eq!(packet["report_ref"], "review");
            assert_eq!(packet["verdict"], "BLOCK");
            assert_eq!(packet["findings"], json!([finding]));
            assert_eq!(packet["in_place_repair"], false);
            assert!(packet.get("digest").is_none());
            assert!(automatic::resume_tx(db, "t", owed.event)?.is_none());
            db.execute_batch("SAVEPOINT unauthorized_repair")?;
            assert_eq!(
                support::coordinator_selects_strategy(
                    db,
                    "t",
                    "targeted_repair",
                    "Attempt a direct repair despite the blocked verdict."
                )
                .unwrap_err()
                .code(),
                "technical_recovery_strategy_not_offered"
            );
            db.execute_batch("ROLLBACK TO unauthorized_repair; RELEASE unauthorized_repair")?;
            support::coordinator_selects_strategy(
                db,
                "t",
                "repair",
                "Revise the empty input handling and add an independent regression check.",
            )?;
            assert_eq!(
                automatic::owed(db, "t")?.unwrap().evidence["strategy"],
                "repair"
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_nodes WHERE node_id GLOB '_fix_*'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_unassignable_review_retains_its_report_without_offering_a_blind_repair() {
    let (_p, store, mut snapshot, _owner) = executed();
    let finding = json!({"node":"n","files":["src/a.rs"],"fix":"a".repeat(7900)});
    submit_review(
        &store,
        &mut snapshot,
        json!({"report_ref":"review","summary":"Needs work","checks":[],
        "verdict":"REQUEST_CHANGES","findings":[finding]}),
    )
    .unwrap();
    store
        .write(|db| {
            release_worker(db, "a")?;
            release_worker(db, "ar")?;
            review::advance_tx(db, "t")?;
            let owed = cortex_core::lifecycle::automatic::owed(db, "t")?.unwrap();
            let packet = &owed.evidence["review_recovery"];
            assert_eq!(packet["review"], "_review_1");
            assert_eq!(packet["report_ref"], "review");
            assert_eq!(packet["in_place_repair"], false);
            assert_eq!(packet["findings"][0], finding);
            assert!(!owed.evidence["available_recovery_strategies"]
                .as_array()
                .unwrap()
                .contains(&json!("targeted_repair")));
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_nodes WHERE node_id GLOB '_fix_*'",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn request_changes_citing_a_failed_check_starts_a_fix_cycle() {
    let (_p, s, mut e, _o) = executed();
    submit_review(&s, &mut e, json!({"report_ref":"review","summary":"The test fails","verdict":"REQUEST_CHANGES",
        "checks":[{"name":"tests","outcome":"failed","tool_call_ref":"native-command:1"}],
        "findings":[{"node":"n","cross_cutting":false,"files":["src/a.rs"],"fix":"Make the test pass"}]})).unwrap();
    let status: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT status FROM runtime_nodes WHERE node_id='_review_1'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(status, "completed");
    s.write(|db| {
        release_worker(db, "a")?;
        release_worker(db, "ar")?;
        review::advance_tx(db, "t")?;
        support::authorize_review_repair(db, "t")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "EXECUTING");
    assert!(s
        .read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE node_id='_fix_1_n'",
            [],
            |r| r.get::<_, i64>(0)
        )? == 1))
        .unwrap());
}

#[test]
fn an_approval_or_explicit_failure_citing_a_failed_check_still_fails_the_review() {
    for result in [
        json!({"report_ref":"review","summary":"ok","verdict":"APPROVE","checks":[{"name":"tests","outcome":"failed","tool_call_ref":"x"}]}),
        json!({"report_ref":"review","summary":"broken","verdict":"REQUEST_CHANGES","assignment_outcome":"failed","checks":[],
            "blocker":{"kind":"tool_unavailable","capability":"project test runner","detail":"The project's test runner is not installed on this host."}}),
    ] {
        let (_p, s, mut e, _o) = executed();
        submit_review(&s, &mut e, result).unwrap();
        let status: String = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT status FROM runtime_nodes WHERE node_id='_review_1'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(status, "failed");
    }
}

fn review_on(model: &str, warning: bool) -> (Project, Store, CoreResult<()>) {
    let (p, s, mut e, _o) = executed();
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        routed(db, "_review_1", "ar", model, warning)
    })
    .unwrap();
    e.artifacts.insert("review".into(), "e".repeat(64));
    let result = s.write(|db| {
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        record_result_tx(
            db,
            "t",
            "ar",
            &json!({"report_ref":"review","summary":"ok","checks":[],"verdict":"APPROVE"}),
            &e,
        )
    });
    (p, s, result)
}

#[test]
fn reviewer_on_the_reviewed_model_is_refused_unless_routing_found_no_other() {
    // Same model, no recorded warning: refused.
    let (_p, _s, result) = review_on("gpt-x", false);
    assert_eq!(result.unwrap_err().code(), "review_not_independent");
    // Same model with the explicit independence warning: proceeds and is visible.
    let (_p, s, result) = review_on("gpt-x", true);
    result.unwrap();
    let (stored, warnings): (String, i64) = s
        .read(|db| {
            Ok((
                db.query_row(
                    "SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'",
                    [],
                    |r| r.get(0),
                )?,
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='REVIEW_INDEPENDENCE_WARNING'",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["review_independence"]["status"],
        "warning"
    );
    assert_eq!(warnings, 1);
    // A different model is recorded as independent.
    let (_p, s, result) = review_on("claude-y", false);
    result.unwrap();
    let stored: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["review_independence"]["status"],
        "independent"
    );
}

fn plan_with_stopped_node() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
        for (id, deps, status, a) in [("stopped", "[]", "running", "as"), ("sibling", "[]", "running", "ab"), ("after", "[\"stopped\"]", "pending", "")] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-backend-dev','Work',?,'[\"src\"]','execution',?,?,NULL)",
                (id, deps, status, if a.is_empty() { None } else { Some(a) }))?;
        }
        stop_assignment_tx(db, "t", "as", "owner stopped it")
    })
    .unwrap();
    (p, s)
}

#[test]
fn owner_stopped_work_is_idle_only_when_nothing_else_can_run() {
    let (_p, s) = plan_with_stopped_node();
    let idle = |s: &Store| {
        s.write(|db| owner_stopped_work_is_idle_tx(db, "t"))
            .unwrap()
    };
    // A running sibling keeps the plan going.
    assert!(!idle(&s));
    s.write(|db| {
        Ok(db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE node_id='sibling'",
            [],
        )?)
    })
    .unwrap();
    // The dependent of the stopped node never becomes runnable.
    assert!(idle(&s));
    // An independent pending node still can run.
    s.write(|db| Ok(db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'free','worker-backend-dev','Work','[\"sibling\"]','[\"src\"]','execution','pending',NULL,NULL)", [])?)).unwrap();
    assert!(!idle(&s));
}

#[test]
fn a_cancellation_made_by_a_return_is_not_an_owner_stop_when_the_coordinator_resumes_the_revision()
{
    let (_p, s) = plan_with_stopped_node();
    s.write(|db| {
        Ok(db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE node_id='sibling'",
            [],
        )?)
    })
    .unwrap();
    assert!(s
        .write(|db| owner_stopped_work_is_idle_tx(db, "t"))
        .unwrap());
    // The runtime returns to the coordinator for the owner stop, which cancels what is left.
    s.write(|db| {
        assert!(return_to_coordinator_tx(
            db,
            "t",
            "worker_stopped_by_owner"
        )?);
        // The coordinator settles back into the same revision without replanning.
        settle_recovery_tx(db, "t", TaskState::Planning)?;
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    // The node cancelled by that return, and the old stop, are consumed: no repeated return.
    assert!(!s.write(|db| owner_stop_unhandled_tx(db, "t")).unwrap());
    assert!(!s
        .write(|db| owner_stopped_work_is_idle_tx(db, "t"))
        .unwrap());
    // A runtime-only cancellation alone never counts as an owner stop.
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','cancelled','a',NULL)", [])?;
        Ok(())
    })
    .unwrap();
    assert!(!s
        .write(|db| owner_stopped_work_is_idle_tx(db, "t"))
        .unwrap());
}

#[test]
fn a_stopped_workers_open_question_is_closed_visibly_and_none_survives_the_return() {
    let (_p, s) = plan_with_stopped_node();
    // The sibling asks the owner a question, then the owner stops that worker too.
    s.write(|db| {
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
            VALUES ('ab','t','xb','worker-backend-dev','ready','ready','cb','es-xb',1,'now','now')", [])?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
            VALUES ('cb','fixture','t','thread','worker','xb',1,'now')", [])?;
        cortex_core::lifecycle::waits::request_tx_bound(db, "t", "cb", "q", &[cortex_core::lifecycle::waits::QuestionForm {
            question: "Which way?".into(), description: None, options: vec!["A".into(), "B".into()] }])?;
        Ok(())
    })
    .unwrap();
    let open = |s: &Store| {
        s.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM pending_questions WHERE status='open'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap()
    };
    assert_eq!(open(&s), 1);
    s.write(|db| stop_assignment_tx(db, "t", "ab", "owner stopped it"))
        .unwrap();
    assert_eq!(open(&s), 0);
    let status: String = s
        .read(|db| Ok(db.query_row("SELECT status FROM pending_questions", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(status, "cancelled");
    s.write(|db| Ok(return_to_coordinator_tx(db, "t", "worker_stopped_by_owner").map(|_| ())?))
        .unwrap();
    assert_eq!(open(&s), 0);
}

#[test]
fn the_owner_stop_blocker_continues_with_the_owner_stop_in_the_evidence() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
        assert_eq!(stop_tx(db, "t", "worker_stopped_by_owner")?, TaskState::Recovering);
        Ok(())
    }).unwrap();
    let asked: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='AUTOMATIC_CONTINUATION'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(asked.contains("worker_stopped_by_owner"));
}

/// Executed, approved by another model, and verified: RECONCILING with a baseline manifest.
fn reconciling(summary: &str) -> (Project, Store, EvidenceSnapshot, OwnerEpoch) {
    let (p, s, mut e, o) = executed_with_complexity("low");
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.summary',?) WHERE node_id='n'", [summary])?;
        let mut before = std::collections::BTreeMap::new();
        before.insert("src/a.rs".to_owned(), "1".repeat(64));
        before.insert("README.md".to_owned(), "2".repeat(64));
        reconciliation::record_baseline_manifest_tx(db, "t", &"a".repeat(64), &before)
    })
    .unwrap();
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        routed(db, "_review_1", "ar", "claude-y", false)
    })
    .unwrap();
    e.artifacts.insert("review".into(), "e".repeat(64));
    s.write(|db| {
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        record_result_tx(
            db,
            "t",
            "ar",
            &json!({"report_ref":"review","summary":"ok","checks":[],"verdict":"APPROVE","goal_coverage":[{"id":"goal","delivered":true}]}),
            &e,
        )?;
        review::advance_tx(db, "t")?;
        let obs = CommandObservation {
            complete: true,
            exit_code: Some(0),
            receipt_ref: "fake:1".into(),
        };
        retain_check_tx(
            db,
            "t",
            &o,
            "check",
            &["cargo".into(), "test".into()],
            &obs,
            &e,
        )?;
        assert!(record_verification_tx(db, "t", &["check".into()], &e)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "RECONCILING");
    s.write(|db| {
        release_worker(db, "a")?;
        release_worker(db, "ar")
    })
    .unwrap();
    for attempt in ["xa", "xr"] {
        e.workers
            .insert(attempt.into(), ProcessObservation::ConfirmedExited);
    }
    (p, s, e, o)
}

#[test]
fn clean_verification_returns_to_coordinator_and_certifies_only_its_result() {
    use lifecycle::{
        driver_step::{prepare_continuation_tx, Continuation, DriverStep, Purpose, Recipient},
        execution::{finish_tx, Finish},
    };
    for legacy in [false, true] {
        let (_p, s, mut evidence, owner) = reconciling("Worker wording");
        let expected = (TaskState::Reconciling, 1);
        s.write(|db| {
            if legacy {
                db.execute(
                    "UPDATE runtime_tasks SET synthesis='Worker wording' WHERE task_id='t'",
                    [],
                )?;
                event_tx(
                    db,
                    "t",
                    "SYNTHESIS_RUNTIME_COMPOSED",
                    json!({"text":"Worker wording"}),
                )?;
            }
            let Finish::Step(DriverStep::Continue {
                state: TaskState::Reconciling,
                revision: 1,
                coordinator: true,
                purpose: Purpose::Reconciliation,
                recipient: Recipient::Coordinator,
                input: Some(input),
            }) = finish_tx(&s, db, "t", &owner, expected, &evidence)?
            else {
                panic!("reconciliation requires the task coordinator");
            };
            assert!(db.query_row(
                "SELECT synthesis IS NULL FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get::<_, bool>(0)
            )?);
            assert!(matches!(
                prepare_continuation_tx(db, "t", &owner, expected, Some(&input))?,
                Continuation::Prompt {
                    state: TaskState::Reconciling,
                    ..
                }
            ));
            assert_eq!(
                reconciliation::submit_synthesis_tx(db, "t", &json!({"text":"Coordinator result"}))
                    .unwrap_err()
                    .code(),
                "final_outcomes_required"
            );
            reconciliation::submit_synthesis_tx(
                db,
                "t",
                &json!({"text":"Coordinator result",
                "outcomes":[{"id":"goal","status":"done","evidence":"review"}]}),
            )?;
            Ok(())
        })
        .unwrap();
        let report = evidence.artifacts.remove("review").unwrap();
        let error = s
            .write(|db| finish_tx(&s, db, "t", &owner, expected, &evidence))
            .err()
            .unwrap();
        assert_eq!(error.code(), "completion_artifact_changed_or_missing");
        evidence.artifacts.insert("review".into(), report);
        let result = s
            .write(|db| finish_tx(&s, db, "t", &owner, expected, &evidence))
            .unwrap();
        assert!(
            matches!(result, Finish::Publish {synthesis,..} if synthesis=="Coordinator result")
        );
        assert_eq!(state(&s), "COMPLETED");
        s.read(|db| {
            for (event, count) in [
                ("SYNTHESIS_RUNTIME_COMPOSED", i64::from(legacy)),
                ("SYNTHESIS_SUBMITTED", 1),
                ("VERIFICATION_PASSED", 1),
                ("NATIVE_COORDINATOR_CONTINUED", 1),
            ] {
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                        [event],
                        |r| r.get::<_, i64>(0)
                    )?,
                    count,
                    "{event}"
                );
            }
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn missing_answer_returns_to_a_valid_coordinator_phase() {
    use lifecycle::{
        driver_step::{DriverStep, Purpose},
        execution::{finish_tx, Finish},
    };
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s)
        .create("t", "question", "owner")
        .unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='ANSWER_READY' WHERE task_id='t'",
            [],
        )?;
        let step = finish_tx(
            &s,
            db,
            "t",
            &owner,
            (TaskState::AnswerReady, 0),
            &EvidenceSnapshot::default(),
        )?;
        assert!(matches!(
            step,
            Finish::Step(DriverStep::Continue {
                state: TaskState::Planning,
                purpose: Purpose::Planning,
                coordinator: true,
                ..
            })
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "PLANNING");
}

#[test]
fn effective_task_language_follows_settings_and_original_input() {
    for (setting, goal, expected) in [
        (Some("en"), "Исправить проверку", "en"),
        (Some("ru"), "Fix the check", "ru"),
        (Some("auto"), "Исправить проверку", "ru"),
        (Some("auto"), "Fix the check", "en"),
        (None, "Исправить проверку", "ru"),
    ] {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", goal, "owner").unwrap();
        s.write(|db| {
            lifecycle::event_tx(db, "t", "NATIVE_START_ADMITTED", json!({"goal":goal}))?;
            if let Some(language) = setting {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_TASK_SETTINGS",
                    json!({"settings":{"language":language}}),
                )?;
            }
            assert_eq!(task_language_tx(db, "t")?, expected);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn escalation_is_scoped_to_the_plan_revision_that_dispatched_the_node() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let previous = |node: &str, revision: i64| {
        s.read(|db| cortex_core::routing::previous_dispatch_engine(db, "t", node, revision))
            .unwrap()
    };
    s.write(|db| {
        event_tx(
            db,
            "t",
            "NATIVE_ROUTE_SELECTED",
            json!({"node":"work","revision":1,"engine":"codex-acp"}),
        )?;
        event_tx(
            db,
            "t",
            "NATIVE_ROUTE_SELECTED",
            json!({"node":"legacy","engine":"codex-acp"}),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(previous("work", 1).as_deref(), Some("codex-acp"));
    assert_eq!(previous("work", 2), None);
    assert_eq!(previous("_review_1", 2), None);
    assert_eq!(previous("other", 1), None);
    assert_eq!(previous("legacy", 1), None);
}

#[test]
fn unverifiable_independence_is_a_visible_warning_and_the_attempt_guard_is_hard() {
    // No route recorded for the reviewer (for example a task in flight across an upgrade).
    let (_p, s, mut e, _o) = executed();
    submit_review(
        &s,
        &mut e,
        json!({"report_ref":"review","summary":"ok","checks":[],"verdict":"APPROVE"}),
    )
    .unwrap();
    let (stored, events): (String, String) = s.read(|db| Ok((
        db.query_row("SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'", [], |r| r.get(0))?,
        db.query_row("SELECT payload_json FROM runtime_events WHERE type='REVIEW_INDEPENDENCE_WARNING'", [], |r| r.get(0))?))).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["review_independence"]["status"],
        "unverified"
    );
    assert!(events.contains("unverified"));
    // A reviewer that is the very attempt that executed work is refused regardless of routes.
    let (_p, s, mut e, _o) = executed();
    e.artifacts.insert("review".into(), "e".repeat(64));
    let err = s
        .write(|db| {
            bind(db, "_review_1", "ar", "xa", "cr")?;
            start_review_tx(db, "t", "ar", &e)?;
            publish(db, "ar", "review")?;
            record_result_tx(
                db,
                "t",
                "ar",
                &json!({"report_ref":"review","summary":"ok","checks":[],"verdict":"APPROVE"}),
                &e,
            )
        })
        .unwrap_err();
    assert_eq!(err.code(), "review_not_independent");
}

/// A started review whose host packet lists `changed`, its channel bound to the
/// assignment so its reads count.
fn review_with_packet(changed: Value) -> (Project, Store, EvidenceSnapshot) {
    let (p, s, mut e, _o) = executed();
    e.artifacts.insert("review".into(), "e".repeat(64));
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        db.execute(
            "UPDATE trusted_channels SET assignment_id='ar' WHERE channel_id='cr'",
            [],
        )?;
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"ar","node":"_review_1",
            "packet":{"changed_files":changed,"read_scope":["**"],"read_scope_covers_change":true,"outside_read_scope":[]}}))?;
        Ok(())
    })
    .unwrap();
    (p, s, e)
}
fn read_completely(s: &Store, path: &str, sha256: &str) {
    use sha2::Digest;
    let key = format!("file-read:{:x}", sha2::Sha256::digest(path.as_bytes()));
    s.write(|db| {
        Ok(db.execute(
            "INSERT INTO runtime_requests VALUES ('t',?,'cr','native_file_read','fixture',?)",
            (key, json!({"complete":true,"sha256":sha256}).to_string()),
        )?)
    })
    .unwrap();
}
fn approve(s: &Store, e: &EvidenceSnapshot) -> CoreResult<()> {
    s.write(|db| {
        record_result_tx(
            db,
            "t",
            "ar",
            &json!({"report_ref":"review","summary":"ok","checks":[],"verdict":"APPROVE"}),
            e,
        )
    })
}
fn approved_checks(s: &Store) -> Value {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT json_extract(result_json,'$.checks') FROM runtime_nodes WHERE node_id='_review_1'",
            [],
            |r| r.get::<_, String>(0),
        )?)
    })
    .map(|c| serde_json::from_str(&c).unwrap())
    .unwrap()
}

/// A change set the host could not enumerate never makes APPROVE impossible: the
/// listed files must still be read completely, and the limit is recorded with the
/// approval as an unverified check the final result must disclose.
#[test]
fn an_unenumerable_change_set_allows_approval_with_a_recorded_limitation() {
    let hash = "c".repeat(64);
    let (_p, s, e) = review_with_packet(
        json!({"files":[{"path":"src/a.rs","change":"written","by":["n"],
        "current_sha256":hash}],"total":1,"complete":false,"source":"recorded writes only"}),
    );
    let missing = s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap();
    assert_eq!(
        missing,
        vec![json!({"path":"src/a.rs","reason":"current complete read is missing or stale"})]
    );
    assert_eq!(
        approve(&s, &e).unwrap_err().code(),
        "review_file_coverage_required"
    );
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    let checks = approved_checks(&s);
    assert_eq!(checks.as_array().unwrap().len(), 1, "{checks}");
    assert_eq!(checks[0]["outcome"], "unverified");
    assert_eq!(
        checks[0]["blocker"],
        "Changes made by commands outside the recorded writes could not be listed; inspect the folder."
    );
    let (limited, gaps) = s
        .read(|db| {
            Ok((
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='REVIEW_CHANGE_SET_LIMITED'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?,
                reconciliation::gaps(db, "t")?,
            ))
        })
        .unwrap();
    assert_eq!(limited, 1);
    assert!(
        gaps.contains_key("changes outside the recorded writes"),
        "{gaps:?}"
    );
}

#[test]
fn a_packet_with_more_files_than_listed_records_the_unlisted_count() {
    let hash = "c".repeat(64);
    let (_p, s, e) = review_with_packet(
        json!({"files":[{"path":"src/a.rs","change":"modified","by":[],
        "current_sha256":hash}],"total":4,"complete":true,
        "more":{"count":3,"by_folder":[{"folder":"gen","files":3}]}}),
    );
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    let checks = approved_checks(&s);
    assert_eq!(checks.as_array().unwrap().len(), 1, "{checks}");
    assert_eq!(checks[0]["name"], "Changed files beyond the review list");
    assert!(checks[0]["blocker"]
        .as_str()
        .unwrap()
        .starts_with("3 changed files"));
}

#[test]
fn a_complete_packet_approval_records_no_limitation() {
    let hash = "c".repeat(64);
    let (_p, s, e) = review_with_packet(
        json!({"files":[{"path":"src/a.rs","change":"modified","by":[],
        "current_sha256":hash}],"total":1,"complete":true}),
    );
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    assert_eq!(approved_checks(&s), json!([]));
}

/// A task whose worker (node `n`, channel `c`) wrote `src/lib.rs` through the
/// gateway and ran one command whose `NATIVE_COMMAND_FINISHED` observation carries
/// `record`, in a shared checkout where another actor has 266 uncommitted changes
/// (`README.md` and `other/*`). The review packet is built from the runtime
/// records, recorded with its binding and the review started on it, as the host
/// does; the snapshot identifies the bound task files.
fn attributed_review(record: Value) -> (Project, Store, EvidenceSnapshot, OwnerEpoch, Value) {
    attributed_review_with(record, &[])
}
/// `attributed_review` with further runtime events of the worker (channel `c`)
/// recorded after its command.
fn attributed_review_with(
    record: Value,
    events: &[(&str, Value)],
) -> (Project, Store, EvidenceSnapshot, OwnerEpoch, Value) {
    attributed_review_scoped(record, events, None)
}
/// `attributed_review_with` where the worker's node declared `scope` (JSON) instead
/// of `["src"]`.
fn attributed_review_scoped(
    record: Value,
    events: &[(&str, Value)],
    scope: Option<&str>,
) -> (Project, Store, EvidenceSnapshot, OwnerEpoch, Value) {
    use std::collections::BTreeMap;
    let (p, s, mut e, owner) = executed();
    if let Some(scope) = scope {
        s.write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET scope_json=? WHERE task_id='t' AND node_id='n'",
                [scope],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let before: BTreeMap<String, String> = [("src/lib.rs", "h0"), ("README.md", "r0")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut current = before.clone();
    current.insert("src/lib.rs".into(), "1".repeat(64));
    current.insert("src/generated.rs".into(), "2".repeat(64));
    current.insert("README.md".into(), "3".repeat(64));
    for n in 0..265 {
        current.insert(format!("other/{n}.txt"), "4".repeat(64));
    }
    let packet = s
        .write(|db| {
            reconciliation::record_baseline_manifest_tx(db, "t", &"a".repeat(64), &before)?;
            db.execute("UPDATE trusted_channels SET assignment_id='a' WHERE channel_id='c'", [])?;
            event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"channel_id":"c","path":"src/lib.rs","sha256":"1".repeat(64)}))?;
            event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"native-command:gen","channel_id":"c","argv":["make","generate"]}))?;
            let mut observation = json!({"tool_call_ref":"native-command:gen","exit_code":0,"complete":true,"settled":true});
            for (k, v) in record.as_object().unwrap() {
                observation[k] = v.clone();
            }
            event_tx(db, "t", "NATIVE_COMMAND_FINISHED", json!({"receipt":{"tool_call_ref":"native-command:gen","argv":["make","generate"],"observation":observation}}))?;
            for (kind, payload) in events {
                event_tx(db, "t", kind, payload.clone())?;
            }
            bind(db, "_review_1", "ar", "xr", "cr")?;
            db.execute("UPDATE trusted_channels SET assignment_id='ar' WHERE channel_id='cr'", [])?;
            let mut packet = reconciliation::review_packet_tx(db, "t", "_review_1", Some(&current), Some(&"i".repeat(64)), &current)?;
            let binding = packet.as_object_mut().unwrap().remove("review_binding").unwrap();
            event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"ar","node":"_review_1","packet":packet,"binding":binding.clone()}))?;
            packet["review_binding"] = binding;
            Ok(packet)
        })
        .unwrap();
    e.artifacts.insert("review".into(), "e".repeat(64));
    // The host identifies every bound file (and, for tests that change them, the
    // task's two files even under a whole-checkout binding).
    let bound: Vec<String> = packet["review_binding"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .chain(["src/lib.rs".to_owned(), "src/generated.rs".to_owned()])
        .collect();
    for path in bound {
        let state = format!("file:644:{}", current[&path]);
        e.task_files.insert(path, state);
    }
    s.write(|db| {
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")
    })
    .unwrap();
    (p, s, e, owner, packet)
}
#[test]
fn review_packet_retains_only_still_outstanding_verification_commands() {
    let (_, _, _, _, packet) = attributed_review_with(
        generated(),
        &[
            (
                "VERIFICATION_FAILED",
                json!({"unresolved_commands":[["make","test"],["make","lint"]]}),
            ),
            (
                "VERIFICATION_PASSED",
                json!({"checks":[{"argv":["make","lint"],"complete":true,"exit_code":0}]}),
            ),
        ],
    );
    assert_eq!(
        packet["outstanding_verification_commands"],
        json!([["make", "test"]])
    );
}

fn generated() -> Value {
    json!({"changed_paths":["src/generated.rs"],"changed_paths_complete":true,"changed_paths_source":"listing"})
}
fn read_task_files(s: &Store) {
    read_completely(s, "src/lib.rs", &"1".repeat(64));
    read_completely(s, "src/generated.rs", &"2".repeat(64));
}
fn missing_paths(s: &Store) -> Vec<String> {
    s.read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap().to_owned())
        .collect()
}
fn bindings(s: &Store) -> Vec<Value> {
    s.read(|db| {
        Ok(db
            .prepare(
                "SELECT payload_json FROM runtime_events WHERE type='REVIEW_STARTED' ORDER BY id",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })
    .unwrap()
    .iter()
    .map(|b| serde_json::from_str(b).unwrap())
    .collect()
}
fn preflight(s: &Store, key: &str, e: &EvidenceSnapshot) -> Option<String> {
    s.write(|db| review::preflight_result_tx(db, "t", "ar", key, e))
        .unwrap()
        .map(|r| r["error"].as_str().unwrap().to_owned())
}

/// Owner store 2026-11-20: a review packet listed 121 changed files, 83 of them
/// other actors' uncommitted work, and three reviews in a row were refused
/// `review_file_coverage_required` for up to 32 unrelated files. Only the task's
/// own changes are required now: its gateway writes and the file its command
/// generated, attributed to the command's node.
#[test]
fn a_review_in_a_dirty_checkout_requires_only_the_tasks_own_changes() {
    let (_p, s, e, _o, packet) = attributed_review(generated());
    let changed = &packet["changed_files"];
    assert_eq!(changed["total"], 2);
    assert_eq!(changed["required"], 2);
    assert_eq!(changed["attribution_complete"], true);
    let file = |path: &str| {
        changed["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .unwrap()
            .clone()
    };
    // A file changed by a command (not a gateway write) is attributed and required.
    assert_eq!(file("src/generated.rs")["by"], json!(["n"]));
    assert_eq!(file("src/generated.rs")["required"], true);
    assert_eq!(file("src/lib.rs")["required"], true);
    assert_eq!(changed["files"].as_array().unwrap().len(), 2);
    assert_eq!(
        packet["review_binding"],
        json!({"kind":"task_files","paths":["src/generated.rs","src/lib.rs"]})
    );
    assert_eq!(bindings(&s)[0]["binding"], "task_files");
    assert_eq!(missing_paths(&s), ["src/generated.rs", "src/lib.rs"]);
    assert_eq!(
        approve(&s, &e).unwrap_err().code(),
        "review_file_coverage_required"
    );
    // Reading the task's two files is enough, with no limitation recorded.
    read_task_files(&s);
    assert!(missing_paths(&s).is_empty());
    approve(&s, &e).unwrap();
    assert_eq!(approved_checks(&s), json!([]));
}

/// Another actor editing the checkout during the review, and after it, never
/// refuses, re-binds or invalidates a review bound to the task's own files;
/// verification compares the same binding.
#[test]
fn an_unrelated_change_never_rebinds_or_invalidates_a_task_file_review() {
    let (_p, s, mut e, o, _) = attributed_review(generated());
    read_task_files(&s);
    for (i, c) in ['c', 'd', 'e', 'f', '7'].into_iter().enumerate() {
        e.project_digest = Some(c.to_string().repeat(64));
        assert_eq!(preflight(&s, &format!("k{i}"), &e), None, "{c}");
    }
    approve(&s, &e).unwrap();
    assert_eq!(bindings(&s).len(), 1);
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    assert_eq!(state(&s), "VERIFYING");
    e.project_digest = Some("8".repeat(64));
    s.write(|db| {
        verification_preflight_tx(db, "t", &e)?;
        assert_eq!(
            review_changed_checkout_tx(db, "t", &e).unwrap_err().code(),
            "verification_revision_unchanged"
        );
        let receipt = json!({
            "tool_call_ref":"fake-executor:1",
            "source_evidence":{
                "kind":"live_checkout",
                "preflight_checkout_digest":"8".repeat(64),
                "after_checkout_digest":"8".repeat(64),
            },
            "observation":{"complete":true,"exit_code":0},
        });
        lifecycle::request_tx(
            db,
            "t",
            "native-verifier-output",
            "check",
            "native_command_output",
            &receipt,
            || Ok(receipt.clone()),
        )?;
        retain_check_tx(
            db,
            "t",
            &o,
            "check",
            &["cargo".into(), "test".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(0),
                receipt_ref: "fake-executor:1".into(),
            },
            &e,
        )?;
        e.project_digest = Some("9".repeat(64));
        assert!(record_verification_tx(db, "t", &["check".into()], &e)?);
        Ok(())
    })
    .unwrap();
    let verified: Value = serde_json::from_str(
        &s.read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='VERIFICATION_PASSED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(verified["observed_checkout_digest"], "9".repeat(64));
    assert_ne!(
        verified["revision_digest"],
        verified["observed_checkout_digest"]
    );
    assert_eq!(verified["source_evidence"]["kind"], "live_checkout");
    let source = &verified["checks"][0]["source_evidence"];
    assert_eq!(
        source["preflight_checkout_digest"],
        source["after_checkout_digest"]
    );
    assert!(source.get("source_digest").is_none());
    assert!(verified["source_evidence"].get("source_digest").is_none());
}

/// A change to a file the task wrote still re-binds a running review and
/// invalidates an approved one.
#[test]
fn a_task_file_change_still_rebinds_the_review_and_invalidates_verification() {
    let (_p, s, mut e, _o, _) = attributed_review(generated());
    read_task_files(&s);
    // A command-attributed file changed during the review.
    e.task_files
        .insert("src/generated.rs".into(), "file:644:changed".into());
    assert_eq!(
        preflight(&s, "k0", &e).as_deref(),
        Some("review_project_revision_changed")
    );
    let bound = bindings(&s);
    assert_eq!(bound.len(), 2);
    assert_eq!(bound[1]["rebind"], 1);
    // Bound to the new state, the next submission on it passes the preflight.
    assert_eq!(preflight(&s, "k1", &e), None);
    approve(&s, &e).unwrap();
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    // A gateway-written file changed after approval: verification refuses and a
    // fresh review is scheduled.
    e.task_files.insert("src/lib.rs".into(), "absent".into());
    s.write(|db| {
        assert_eq!(
            verification_preflight_tx(db, "t", &e).unwrap_err().code(),
            "verification_review_revision_changed"
        );
        review_changed_checkout_tx(db, "t", &e)
    })
    .unwrap();
    assert_eq!(state(&s), "REVIEWING");
}

#[test]
fn a_rebound_review_can_finish_new_bytes_without_another_reviewer() {
    let (_p, s, mut e, _o, mut packet) = attributed_review(generated());
    for _ in 0..2 {
        s.write(|db| {
            event_tx(
                db,
                "t",
                "WORKER_RESULT_REFUSED",
                json!({"assignment_ref":"ar","code":"review_file_coverage_required",
                    "missing":["src/lib.rs (current complete read is missing or stale)"]}),
            )
        })
        .unwrap();
    }
    read_completely(&s, "src/lib.rs", &"1".repeat(64));
    let changed = "5".repeat(64);
    e.task_files
        .insert("src/generated.rs".into(), format!("file:644:{changed}"));
    assert_eq!(
        preflight(&s, "rebind", &e).as_deref(),
        Some("review_project_revision_changed")
    );
    let binding = packet
        .as_object_mut()
        .unwrap()
        .remove("review_binding")
        .unwrap();
    let files = packet["changed_files"]["files"].as_array_mut().unwrap();
    let file = files
        .iter_mut()
        .find(|f| f["path"] == "src/generated.rs")
        .unwrap();
    file["current_sha256"] = json!(changed);
    s.write(|db| {
        event_tx(
            db,
            "t",
            "REVIEW_PACKET",
            json!({"assignment_ref":"ar","node":"_review_1","packet":packet,"binding":binding}),
        )
    })
    .unwrap();
    assert_eq!(missing_paths(&s), ["src/generated.rs"]);
    assert_eq!(
        approve(&s, &e).unwrap_err().code(),
        "review_file_coverage_required"
    );
    read_completely(&s, "src/generated.rs", &changed);
    approve(&s, &e).unwrap();
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    assert_eq!(state(&s), "VERIFYING");
    assert!(approved_checks(&s).as_array().unwrap().is_empty());
}

/// Without the bound files' states a task-file binding is unavailable, never
/// satisfied by the whole checkout's digest.
#[test]
fn a_task_file_binding_without_the_files_states_is_unavailable() {
    let (_p, s, e, _o, _) = attributed_review(generated());
    let bare = EvidenceSnapshot {
        project_digest: e.project_digest.clone(),
        ..Default::default()
    };
    assert_eq!(
        s.write(|db| review::preflight_result_tx(db, "t", "ar", "k0", &bare))
            .unwrap_err()
            .code(),
        "review_revision_unavailable"
    );
    assert_eq!(bindings(&s).len(), 1);
}

/// Incomplete attribution preserves the known coverage requirements and binds the
/// files under the task's declared scopes to protect changes whose exact paths are
/// unknown. Owner store 2026-12-10: a clean review was discarded again and again
/// because another task edited unrelated files of the same checkout; a change
/// outside the declared scopes no longer re-binds the review, a change of a bound
/// file still does.
#[test]
fn incomplete_command_attribution_still_requires_only_the_tasks_own_changes() {
    for (record, reason) in [
        (
            json!({"changed_paths_complete":false,"changed_paths_reason":"too_many_paths"}),
            "too_many_paths",
        ),
        // A receipt from before change records were kept.
        (json!({}), "command_without_change_record"),
    ] {
        let (_p, s, mut e, _o, packet) = attributed_review(record);
        let changed = &packet["changed_files"];
        assert_eq!(changed["attribution_complete"], false, "{reason}");
        assert_eq!(changed["attribution"]["reason"], reason);
        assert_eq!(changed["required"], 1, "{reason}");
        assert_eq!(changed["total"], 2, "{reason}");
        assert_eq!(
            packet["review_binding"],
            json!({"kind":"task_files","paths":["src/generated.rs","src/lib.rs"],
                "scope":"declared_scopes","scopes":["src"],"reason":reason})
        );
        assert_eq!(bindings(&s)[0]["binding"], "task_files");
        assert_eq!(bindings(&s)[0]["binding_scope"], "declared_scopes");
        read_task_files(&s);
        assert!(missing_paths(&s).is_empty(), "{reason}");
        // Another task changes README.md and other/*: the review stays bound.
        e.project_digest = Some("c".repeat(64));
        assert_eq!(preflight(&s, "k0", &e), None, "{reason}");
        assert_eq!(bindings(&s).len(), 1, "{reason}");
        // A file under the declared scope changes: the review re-binds, charged to
        // the runtime because no writer of this task changed it.
        e.task_files
            .insert("src/generated.rs".into(), "file:644:changed".into());
        assert_eq!(
            preflight(&s, "k1", &e).as_deref(),
            Some("review_project_revision_changed"),
            "{reason}"
        );
        let bound = bindings(&s);
        assert_eq!(bound[1]["binding_scope"], "declared_scopes", "{reason}");
        assert_eq!(bound[1]["drift"], "external", "{reason}");
    }
}

/// Issue 93: runtime verification began and was invalidated within 30 s by a
/// change elsewhere in the shared checkout, returning the task to review.
/// Verification compares the review's declared-scope binding: another task's edit
/// outside the scopes neither refuses nor invalidates it, an edit of a bound file
/// still does, and the record names the declared-scope binding. Only an approved
/// whole-checkout binding invalidated by drift counts as exhausted external drift.
#[test]
fn verification_of_a_declared_scope_review_ignores_unrelated_changes() {
    let record = json!({"changed_paths_complete":false,"changed_paths_reason":"outcome_unknown"});
    let (_p, s, mut e, _o, packet) = attributed_review_scoped(record, &[], None);
    assert_eq!(packet["review_binding"]["scope"], "declared_scopes");
    read_task_files(&s);
    approve(&s, &e).unwrap();
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    assert_eq!(state(&s), "VERIFYING");
    // Another task changes README.md and other/*: verification proceeds.
    e.project_digest = Some("8".repeat(64));
    s.write(|db| {
        verification_preflight_tx(db, "t", &e)?;
        assert_eq!(
            review_changed_checkout_tx(db, "t", &e).unwrap_err().code(),
            "verification_revision_unchanged"
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "VERIFYING");
    // A file under the declared scope changes: verification refuses and the task
    // returns to review.
    e.task_files
        .insert("src/generated.rs".into(), "file:644:changed".into());
    s.write(|db| {
        assert_eq!(
            verification_preflight_tx(db, "t", &e).unwrap_err().code(),
            "verification_review_revision_changed"
        );
        review_changed_checkout_tx(db, "t", &e)
    })
    .unwrap();
    assert_eq!(state(&s), "REVIEWING");
    let changed: Value = serde_json::from_str(
        &s.read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='VERIFICATION_REVISION_CHANGED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(changed["binding"]["kind"], "task_files");
    assert_eq!(changed["binding"]["scope"], "declared_scopes");
    assert!(!s
        .read(|db| review::external_drift_exhausted(db, "t"))
        .unwrap());
}

/// A whole-checkout review keeps refusing on other actors' changes; past the
/// rebind budget the refusal is charged to the runtime and marks the task's
/// external drift as exhausted, so the next review admission uses a snapshot or a
/// quiet checkout (`scheduler::policy::review_snapshot_candidate`).
#[test]
fn external_drift_past_the_rebind_budget_is_recorded_as_exhausted() {
    let record = json!({"changed_paths_complete":false,"changed_paths_reason":"outcome_unknown"});
    let (_p, s, mut e, _o, _) = attributed_review_scoped(record, &[], Some("[\".\"]"));
    assert_eq!(bindings(&s)[0]["binding_scope"], "checkout");
    let mut refusals = Vec::new();
    for (i, c) in ['c', 'd', 'e', 'f', '7'].into_iter().enumerate() {
        e.project_digest = Some(c.to_string().repeat(64));
        refusals.push(preflight(&s, &format!("k{i}"), &e));
    }
    assert_eq!(
        refusals.last().cloned().flatten().as_deref(),
        Some("review_project_revision_unstable")
    );
    assert!(s
        .read(|db| review::external_drift_exhausted(db, "t"))
        .unwrap());
}

/// A node that declared the whole project leaves no narrower set: incomplete
/// attribution then still binds the whole checkout.
#[test]
fn incomplete_attribution_with_a_whole_project_scope_binds_the_checkout() {
    let record = json!({"changed_paths_complete":false,"changed_paths_reason":"too_many_paths"});
    let (_p, s, mut e, _o, packet) = attributed_review_scoped(record, &[], Some("[\".\"]"));
    assert_eq!(
        packet["review_binding"],
        json!({"kind":"checkout","reason":"too_many_paths"})
    );
    assert_eq!(bindings(&s)[0]["binding_scope"], "checkout");
    e.project_digest = Some("c".repeat(64));
    assert_eq!(
        preflight(&s, "k0", &e).as_deref(),
        Some("review_project_revision_changed")
    );
}

#[test]
fn shared_command_and_turn_listings_do_not_claim_266_unrelated_edits() {
    let paths = (0..265)
        .map(|i| format!("other/{i}.txt"))
        .chain(["README.md".to_string(), "src/generated.rs".to_string()])
        .collect::<Vec<_>>();
    let (_p, store, _e, _owner, packet) = attributed_review_with(
        json!({"changed_paths_complete":true,"changed_paths":paths}),
        &[
            (
                "NATIVE_WRITER_TURN_STARTED",
                json!({"channel_id":"c","turn":"writer"}),
            ),
            (
                "NATIVE_WRITER_TURN_CHANGES",
                json!({"channel_id":"c","turn":"writer",
                "native_mutation":true,"changed_paths_complete":true,"changed_paths":paths}),
            ),
        ],
    );
    assert_eq!(packet["changed_files"]["required"], 2);
    assert_eq!(packet["changed_files"]["total"], 2);
    assert_eq!(packet["changed_files"]["unresolved_observations"], 266);
    assert_eq!(packet["changed_files"]["attribution_complete"], false);
    assert!(packet["changed_files"]["more"].is_null());
    assert_eq!(
        packet["review_binding"]["paths"],
        json!(["src/generated.rs", "src/lib.rs"])
    );
    assert_eq!(missing_paths(&store), ["src/generated.rs", "src/lib.rs"]);
}

#[test]
fn retried_observation_keeps_original_scope_grants_and_independent_writes() {
    let (_p, store, _e, _owner, _) = attributed_review_scoped(generated(), &[], None);
    TaskMachine::new(&store)
        .create("other", "other goal", "owner")
        .unwrap();
    store.write(|db| {
        // The channel remains bound to the first attempt after the node is reassigned.
        bind(db, "n", "old", "old-attempt", "old-channel")?;
        db.execute("UPDATE trusted_channels SET assignment_id='old' WHERE channel_id='old-channel'", [])?;
        let created = json!({"revision":1,"node":"n","assignment_ref":"old"});
        event_tx(db, "t", "ASSIGNMENT_CREATED", created.clone())?;
        event_tx(db, "t", "ACCESS_GRANTED", json!({"assignment_ref":"old","added_paths":["granted.txt"]}))?;
        event_tx(db, "t", "NATIVE_WRITER_TURN_STARTED", json!({"channel_id":"old-channel","turn":"old-turn"}))?;
        event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"channel_id":"old-channel","ref":"old-command"}))?;
        event_tx(db, "other", "NATIVE_PROJECT_WRITTEN", json!({"path":"peer.txt","sha256":"4".repeat(64)}))?;
        event_tx(db, "t", "NATIVE_COMMAND_FINISHED", json!({"receipt":{"tool_call_ref":"old-command",
            "observation":{"changed_paths_complete":true,"changed_paths":["peer.txt","src/own.rs"]}}}))?;
        event_tx(db, "t", "NATIVE_WRITER_TURN_CHANGES", json!({"channel_id":"old-channel","turn":"old-turn",
            "native_mutation":true,"changed_paths_complete":true,"changed_paths":["peer.txt","granted.txt","receipt.txt"]}))?;
        event_tx(db, "t", "ASSIGNMENT_RETRIED", created.clone())?;
        event_tx(db, "t", "PLAN_AMENDED", json!({"revision":1,"nodes":{"added":["sibling"],"changed":[],"cancelled":[]}}))?;
        db.execute("UPDATE runtime_nodes SET assignment_ref='a' WHERE assignment_ref='old'", [])?;
        event_tx(db, "t", "ASSIGNMENT_CREATED", json!({"revision":1,"node":"n","assignment_ref":"a"}))?;
        // A later peer edit invalidates the concurrent hash match. A real receipt
        // remains stronger evidence than any inference from a shared listing.
        event_tx(db, "other", "NATIVE_PROJECT_WRITTEN", json!({"path":"peer.txt","sha256":"5".repeat(64)}))?;
        event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"channel_id":"c","path":"receipt.txt","sha256":"5".repeat(64)}))?;
        let current = ["src/lib.rs", "src/generated.rs", "src/own.rs", "peer.txt", "granted.txt", "receipt.txt"]
            .into_iter().map(|path| (path.to_owned(), "5".repeat(64))).collect();
        let packet = || reconciliation::review_packet_tx(db, "t", "_review_1", Some(&current), None, &current);
        let reviewed = packet()?;
        assert_eq!(reviewed["changed_files"]["unresolved_observations"], 1);
        assert_eq!(reviewed["changed_files"]["attribution_complete"], false);
        assert_eq!(reviewed["review_binding"]["paths"], json!([
            "granted.txt","receipt.txt","src/generated.rs","src/lib.rs","src/own.rs"
        ]));
        for path in ["granted.txt", "src/own.rs"] {
            let file = reviewed["changed_files"]["files"].as_array().unwrap().iter().find(|f| f["path"] == path).unwrap();
            assert_eq!(file["required"], true);
            assert_eq!(file["by"], json!(["n"]));
        }
        // A replay or a scope replacement cannot justify narrowing the old observation.
        for (kind, evidence) in [
            ("ASSIGNMENT_CREATED", created),
            ("PLAN_AMENDED", json!({"revision":1,"nodes":{"changed":["n"]}})),
            ("ASSIGNMENT_RETRIED", json!({"revision":1,"node":"n","handoff":true})),
        ] {
            db.execute_batch("SAVEPOINT uncertain_history")?;
            event_tx(db, "t", kind, evidence)?;
            assert!(packet()?["changed_files"]["files"].as_array().unwrap().iter()
                .any(|f| f["path"] == "peer.txt" && f["required"] == true), "{kind}");
            db.execute_batch("ROLLBACK TO uncertain_history; RELEASE uncertain_history")?;
        }
        Ok(())
    }).unwrap();
}

#[test]
fn broad_shared_observation_remains_required_when_authorship_is_unresolved() {
    let (_p, _s, _e, _owner, packet) = attributed_review_scoped(
        json!({"changed_paths_complete":true,"changed_paths":["README.md"]}),
        &[],
        Some(r#"["."]"#),
    );
    let candidate = &packet["changed_files"]["files"][0];
    assert_eq!(candidate["path"], "README.md");
    assert_eq!(candidate["provenance"], "observed_during_execution");
    assert_eq!(candidate["required"], true);
}

#[test]
fn concurrent_receipt_excludes_only_matching_bytes_without_a_task_write() {
    let (_p, store, _e, _owner, _) = attributed_review_scoped(generated(), &[], Some(r#"["."]"#));
    TaskMachine::new(&store)
        .create("other", "other goal", "owner")
        .unwrap();
    store
        .write(|db| {
            event_tx(
                db,
                "t",
                "NATIVE_WRITER_TURN_STARTED",
                json!({"channel_id":"c","turn":"concurrent"}),
            )?;
            let hash = "7".repeat(64);
            for path in ["src/lib.rs", "README.md", "conflict.txt"] {
                event_tx(
                    db,
                    "other",
                    "NATIVE_PROJECT_WRITTEN",
                    json!({"path":path,"sha256":hash}),
                )?;
            }
            event_tx(
                db,
                "t",
                "NATIVE_WRITER_TURN_CHANGES",
                json!({"channel_id":"c","turn":"concurrent",
            "native_mutation":true,"changed_paths_complete":true,
            "changed_paths":["src/lib.rs","README.md","conflict.txt"]}),
            )?;
            let current = std::collections::BTreeMap::from([
                ("src/lib.rs".to_string(), hash.clone()),
                ("README.md".to_string(), hash),
                ("conflict.txt".to_string(), "8".repeat(64)),
            ]);
            let packet = reconciliation::review_packet_tx(
                db,
                "t",
                "_review_1",
                Some(&current),
                None,
                &current,
            )?;
            assert_eq!(packet["changed_files"]["required"], 2);
            assert_eq!(packet["changed_files"]["files"][0]["path"], "conflict.txt");
            assert_eq!(packet["changed_files"]["files"][1]["path"], "src/lib.rs");
            assert_eq!(
                packet["changed_files"]["files"][1]["last_write"]["matches_current"],
                false
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn concurrent_integration_excludes_only_verified_transfers_to_the_shared_checkout() {
    use sha2::{Digest, Sha256};
    let (_p, store, _e, _owner, _) = attributed_review_scoped(generated(), &[], Some(r#"["."]"#));
    TaskMachine::new(&store)
        .create("other", "other goal", "owner")
        .unwrap();
    store
        .write(|db| {
            let root: String =
                db.query_row("SELECT project_root FROM tasks WHERE id='t'", [], |row| {
                    row.get(0)
                })?;
            let target = format!("{:x}", Sha256::digest(root.as_bytes()));
            let hash = "7".repeat(64);
            let paths = [
                "foreign",
                "present",
                "merged",
                "elsewhere",
                "drift",
                "src/lib.rs",
            ];
            event_tx(
                db,
                "t",
                "NATIVE_WRITER_TURN_STARTED",
                json!({"channel_id":"c","turn":"transfer"}),
            )?;
            for path in paths {
                let destination = if path == "elsewhere" {
                    "wrong"
                } else {
                    &target
                };
                event_tx(
                    db,
                    "other",
                    "ASSIGNMENT_WORKTREE_INTEGRATED",
                    json!({"ordinary_target":destination,"paths":[path],
                        "path_hashes":{(path):hash},"three_way":path == "merged",
                        "already_present":if path == "present" { vec![path] } else { vec![] }}),
                )?;
            }
            event_tx(
                db,
                "t",
                "NATIVE_WRITER_TURN_CHANGES",
                json!({"channel_id":"c","turn":"transfer","native_mutation":true,
                    "changed_paths_complete":true,"changed_paths":paths}),
            )?;
            let mut current =
                std::collections::BTreeMap::from(paths.map(|path| (path.to_owned(), hash.clone())));
            current.insert("drift".into(), "8".repeat(64));
            let packet = reconciliation::review_packet_tx(
                db,
                "t",
                "_review_1",
                Some(&current),
                None,
                &current,
            )?;
            assert_eq!(packet["changed_files"]["required"], 5);
            assert_eq!(
                packet["review_binding"]["paths"],
                json!([
                    "drift",
                    "elsewhere",
                    "merged",
                    "present",
                    "src/generated.rs",
                    "src/lib.rs"
                ])
            );
            Ok(())
        })
        .unwrap();
}

/// A writing worker's turn whose engine could change files without a receipt
/// attributes the paths that changed during it; a turn without that possibility
/// attributes nothing, and a turn without a complete record falls back.
#[test]
fn a_writing_turns_changes_are_the_tasks_and_an_unrecorded_turn_falls_back() {
    let turn = |changes: Value| {
        let mut finished = json!({"channel_id":"c","turn":"turn-1"});
        for (k, v) in changes.as_object().unwrap() {
            finished[k] = v.clone();
        }
        vec![
            (
                "NATIVE_WRITER_TURN_STARTED",
                json!({"channel_id":"c","turn":"turn-1"}),
            ),
            ("NATIVE_WRITER_TURN_CHANGES", finished),
            (
                "NATIVE_TURN_SETTLED",
                json!({"channel_id":"c","stop_reason":"end_turn","writer":true}),
            ),
        ]
    };
    let readme = |packet: &Value| {
        packet["changed_files"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "README.md")
            .unwrap()
            .clone()
    };
    // An engine-native edit inside the turn (codex-acp): attributed to the node.
    let (_p, _s, _e, _o, packet) = attributed_review_scoped(
        generated(),
        &turn(
            json!({"native_mutation":true,"changed_paths":["README.md"],"changed_paths_complete":true}),
        ),
        Some(r#"["src","README.md"]"#),
    );
    assert_eq!(packet["changed_files"]["attribution_complete"], true);
    assert_eq!(packet["changed_files"]["required"], 3);
    assert_eq!(readme(&packet)["required"], true);
    assert_eq!(readme(&packet)["by"], json!(["n"]));
    // A turn whose engine could not write without a receipt attributes nothing.
    let (_p, _s, _e, _o, packet) = attributed_review_with(
        generated(),
        &turn(
            json!({"native_mutation":false,"changed_paths":["README.md"],"changed_paths_complete":true}),
        ),
    );
    assert_eq!(packet["changed_files"]["required"], 2);
    assert_eq!(packet["changed_files"]["total"], 2);
    // Incomplete, unsettled and unrecorded turns still require only recorded changes.
    for (events, reason) in [
        (
            turn(
                json!({"native_mutation":true,"changed_paths_complete":false,"changed_paths_reason":"turn_outcome_unknown"}),
            ),
            "turn_outcome_unknown",
        ),
        (
            vec![(
                "NATIVE_WRITER_TURN_STARTED",
                json!({"channel_id":"c","turn":"turn-2"}),
            )],
            "turn_unsettled",
        ),
        // A worker turn settled by an earlier build, which kept no change record.
        (
            vec![(
                "NATIVE_TURN_SETTLED",
                json!({"channel_id":"c","stop_reason":"end_turn"}),
            )],
            "turn_without_change_record",
        ),
    ] {
        let (_p, _s, _e, _o, packet) = attributed_review_with(generated(), &events);
        assert_eq!(packet["changed_files"]["attribution"]["reason"], reason);
        assert_eq!(packet["changed_files"]["required"], 2, "{reason}");
        assert_eq!(
            packet["review_binding"],
            json!({"kind":"task_files","paths":["src/generated.rs","src/lib.rs"],
                "scope":"declared_scopes","scopes":["src"],"reason":reason})
        );
    }
}

/// Owner store 2026-11-21: one review was refused five times for unread files and
/// the task waited on the owner. After two coverage refusals of the same review
/// assignment the result is recorded, and every file still unread is disclosed as
/// an unverified limit of the approval.
#[test]
fn repeated_coverage_refusals_record_the_review_with_unread_files_disclosed() {
    let (_p, s, _e, _o, _packet) = attributed_review(generated());
    let approve = json!({"verdict":"APPROVE"});
    let outstanding = |s: &Store| {
        s.read(|db| outstanding_tx(db, "t", "ar", "review", &approve))
            .unwrap()
            .map(|(code, _)| code)
    };
    assert_eq!(outstanding(&s), Some("review_file_coverage_required"));
    for n in 0..2 {
        s.write(|db| {
            event_tx(
                db,
                "t",
                "WORKER_RESULT_REFUSED",
                json!({"assignment_ref":"ar","code":"review_file_coverage_required","n":n}),
            )
        })
        .unwrap();
    }
    assert_eq!(outstanding(&s), None);
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "ar"))
        .unwrap();
    let unread = limits
        .iter()
        .find(|l| l["name"] == "Changed files the reviewer did not read")
        .expect("disclosed");
    assert_eq!(unread["outcome"], "unverified");
    assert_eq!(unread["paths"], json!(["src/generated.rs", "src/lib.rs"]));
}

/// A high-risk review whose required files stayed unread after the bounded coverage
/// refusals was recorded as an approval and opened verification, with the unread
/// files only disclosed as limits. The same result is now recorded as INCOMPLETE
/// naming the unread files: it never reaches verification, a follow-up review slice
/// is scheduled for exactly those files, and the lineage's earlier refusals do not
/// excuse them again in that slice. An approval whose required files were all read is
/// unaffected (`an_unrelated_change_never_rebinds_or_invalidates_a_task_file_review`).
#[test]
fn an_approval_with_required_files_still_unread_is_recorded_incomplete_and_never_verifies() {
    let (_p, s, e, _o, packet) = attributed_review(generated());
    for n in 0..2 {
        s.write(|db| {
            event_tx(
                db,
                "t",
                "WORKER_RESULT_REFUSED",
                json!({"assignment_ref":"ar","code":"review_file_coverage_required","n":n,
                    "missing":["src/generated.rs (current complete read is missing or stale)",
                               "src/lib.rs (current complete read is missing or stale)"]}),
            )
        })
        .unwrap();
    }
    // The bounded refusals are exhausted, so the result is accepted for recording.
    approve(&s, &e).unwrap();
    let recorded: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(recorded["verdict"], "INCOMPLETE", "{recorded}");
    assert_eq!(recorded["reviewer_verdict"], "APPROVE");
    assert_eq!(recorded["review_partial_coverage"], true);
    let gap = &recorded["not_covered"][0];
    assert_eq!(gap["blocker"], "tool_unavailable");
    let reason = gap["reason"].as_str().unwrap();
    assert!(
        reason.contains("src/generated.rs") && reason.contains("src/lib.rs"),
        "{reason}"
    );
    let count = |kind: &str| {
        s.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type=?",
                [kind],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap()
    };
    assert_eq!(count("REVIEW_PARTIAL_COVERAGE"), 1);
    // The task does not advance to verification; a follow-up slice is scheduled.
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    assert_ne!(state(&s), TaskState::Verifying.as_str());
    assert_eq!(count("REVIEW_RERUN"), 1);
    // The follow-up slice must read the files the first review left unread, although
    // the lineage's refusals settled them for the first review.
    s.write(|db| {
        bind(db, "_review_2", "ar2", "xr2", "cr2")?;
        db.execute("UPDATE trusted_channels SET assignment_id='ar2' WHERE channel_id='cr2'", [])?;
        let mut slice = packet.clone();
        slice.as_object_mut().unwrap().remove("review_binding");
        event_tx(
            db,
            "t",
            "REVIEW_PACKET",
            json!({"assignment_ref":"ar2","node":"_review_2","packet":slice,"binding":{"kind":"checkout"}}),
        )
    })
    .unwrap();
    let missing = |assignment: &str| -> Vec<String> {
        s.read(|db| review_coverage_missing_tx(db, "t", assignment, &json!({"verdict":"APPROVE"})))
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(missing("ar").is_empty(), "settled for the first review");
    assert_eq!(missing("ar2"), ["src/generated.rs", "src/lib.rs"]);
}

/// Required changed files beyond the packet's individual list are a coverage gap
/// too once the task's own files are known: the approval is recorded INCOMPLETE and
/// the follow-up slice lists the files no earlier review read first. A count of
/// unattributed changes beyond the list stays a disclosed limit only.
#[test]
fn an_approval_with_required_files_beyond_the_list_is_not_recorded_as_approved() {
    let hash = "c".repeat(64);
    let (_p, s, e) = review_with_packet(
        json!({"files":[{"path":"src/a.rs","change":"modified","by":["n"],"required":true,
        "current_sha256":hash}],"total":4,"complete":true,"attribution_complete":true,"required":4,
        "more":{"count":3,"required":3,"by_folder":[{"folder":"gen","files":3}]}}),
    );
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    let recorded: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(recorded["verdict"], "INCOMPLETE", "{recorded}");
    assert_eq!(
        recorded["not_covered"][0]["item"],
        "Required changed files beyond the review list"
    );
    assert!(recorded["not_covered"][0]["reason"]
        .as_str()
        .unwrap()
        .starts_with("3 required changed files"));
}

/// Owner store 2026-12-11: a review left 506 required files beyond its list, one
/// follow-up slice met the same gap and the coordinator asked the owner whether to
/// continue in parts. A coverage gap is the runtime's to settle: it schedules further
/// review slices while each slice leaves fewer required files uncovered, outside the
/// review-cycle budget, and never routes the gap as an owner decision. When a slice
/// makes no progress the gap takes the ordinary technical dead-end route.
#[test]
fn a_coverage_gap_is_reviewed_in_further_slices_without_an_owner_question() {
    let hash = "c".repeat(64);
    let (_p, s, e) = review_with_packet(
        json!({"files":[{"path":"src/a.rs","change":"modified","by":["n"],"required":true,
        "current_sha256":hash}],"total":4,"complete":true,"attribution_complete":true,"required":4,
        "more":{"count":3,"required":3,"by_folder":[{"folder":"gen","files":3}]}}),
    );
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    let count = |kind: &str| {
        s.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type=?",
                [kind],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap()
    };
    let recorded: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE node_id='_review_1'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(
        recorded["not_covered"][0]["required_files"], 3,
        "{recorded}"
    );
    s.write(|db| review::advance_tx(db, "t")).unwrap();
    assert_eq!(state(&s), TaskState::Reviewing.as_str());
    let slices = |s: &Store| -> Vec<Value> {
        s.read(|db| {
            let mut statement = db.prepare(
                "SELECT payload_json FROM runtime_events WHERE type='REVIEW_RERUN' ORDER BY id",
            )?;
            let rows = statement
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows
                .iter()
                .map(|raw| serde_json::from_str(raw).unwrap())
                .collect())
        })
        .unwrap()
    };
    let first = slices(&s);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["coverage_chunk"], true);
    assert_eq!(first[0]["required_gap"], 3);
    // Each slice that leaves fewer required files uncovered gets another slice, even
    // though it is itself a follow-up review.
    let complete_slice = |s: &Store, node: &str, gap: i64| {
        s.write(|db| {
            let result = json!({"verdict":"INCOMPLETE","reviewer_verdict":"APPROVE",
                "review_partial_coverage":true,"report_ref":format!("report-{node}"),
                "not_covered":[{"item":"Required changed files beyond the review list",
                    "blocker":"tool_unavailable","required_files":gap,
                    "reason":format!("{gap} required changed files were not in the review's individual file list, so the review could not read them")}]});
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id='t' AND node_id=?",
                (result.to_string(), node),
            )?;
            review::advance_tx(db, "t")
        })
        .unwrap();
    };
    let second = first[0]["rerun"].as_str().unwrap().to_owned();
    complete_slice(&s, &second, 2);
    let after = slices(&s);
    assert_eq!(after.len(), 2);
    assert_eq!(after[1]["required_gap"], 2);
    assert_eq!(after[1]["slice"], 2);
    assert_eq!(state(&s), TaskState::Reviewing.as_str());
    // A slice that covers nothing new ends the slices: no owner decision, no question.
    let third = after[1]["rerun"].as_str().unwrap().to_owned();
    complete_slice(&s, &third, 2);
    assert_eq!(slices(&s).len(), 2);
    assert_ne!(state(&s), TaskState::Verifying.as_str());
    let routed: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='REVIEW_DEAD_END_ROUTED' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(
        routed["blocked"][0]["blocker"], "tool_unavailable",
        "{routed}"
    );
    assert_eq!(count("USER_QUESTION_REQUESTED"), 0);
    assert_eq!(count("OWNER_DECISION_REQUIRED"), 0);
}

/// A later review round need not re-read a file an earlier completed review of
/// the task read at the same bytes (owner store 2026-11-22: every fix round
/// re-required ~80 unchanged files and the review hit its cycle limit). A file
/// whose bytes changed since still needs a fresh read, and the packet marks only
/// the unchanged one.
#[test]
fn a_later_review_round_skips_files_an_earlier_review_read_at_the_same_bytes() {
    let same = "a".repeat(64);
    let earlier_changed = "b".repeat(64);
    let now_changed = "c".repeat(64);
    let (_p, s, e) = review_with_packet(json!({"files":[
        {"path":"SECURITY.md","change":"written","by":["n"],"current_sha256":same},
        {"path":"src/a.rs","change":"written","by":["n"],"current_sha256":now_changed}],
        "total":2,"complete":true}));
    use sha2::Digest;
    let key = |p: &str| format!("file-read:{:x}", sha2::Sha256::digest(p.as_bytes()));
    s.write(|db| {
        // An earlier review round, completed, whose channel read both files.
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
            VALUES ('t',0,'_review_0','worker-code-reviewer','review','[]','[]','review','completed','ar0')", [])?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
            VALUES ('cr0','fixture','t','thread0','worker','ar0','xr0',1,'now')", [])?;
        for (path, sha) in [("SECURITY.md", &same), ("src/a.rs", &earlier_changed)] {
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'cr0','native_file_read','fixture',?)",
                (key(path), json!({"complete":true,"sha256":sha}).to_string()))?;
        }
        Ok(())
    })
    .unwrap();
    let missing = s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap();
    assert_eq!(
        missing,
        vec![json!({"path":"src/a.rs","reason":"current complete read is missing or stale"})]
    );
    let mut packet = json!({"changed_files":{"files":[
        {"path":"SECURITY.md","current_sha256":same},
        {"path":"src/a.rs","current_sha256":now_changed}]}});
    s.read(|db| {
        cortex_core::lifecycle::completion::mark_reviewed_before(db, "t", "ar", &mut packet)
    })
    .unwrap();
    assert_eq!(packet["changed_files"]["files"][0]["reviewed_before"], true);
    assert!(packet["changed_files"]["files"][1]
        .get("reviewed_before")
        .is_none());
    assert!(packet["changed_files"]["reviewed_before_guidance"].is_string());
    read_completely(&s, "src/a.rs", &now_changed);
    approve(&s, &e).unwrap();
}

/// A review assignment the runtime replaced after it was lost (a service restart or
/// a lost worker: `ASSIGNMENT_RETRIED` with `previous_assignment`) keeps the reads its
/// channel already made: the replacement does not start the whole change set again,
/// only the files whose bytes changed since need a fresh read.
#[test]
fn a_replaced_review_assignment_keeps_the_reads_it_made_at_the_same_bytes() {
    let same = "a".repeat(64);
    let moved = "b".repeat(64);
    let now_moved = "c".repeat(64);
    let (_p, s, _e) = review_with_packet(json!({"files":[
        {"path":"src/same.rs","change":"written","by":["n"],"current_sha256":same},
        {"path":"src/moved.rs","change":"written","by":["n"],"current_sha256":now_moved}],
        "total":2,"complete":true}));
    use sha2::Digest;
    let key = |p: &str| format!("file-read:{:x}", sha2::Sha256::digest(p.as_bytes()));
    s.write(|db| {
        // The lost assignment `ar0` of the same review node: never completed, its node
        // row now belongs to the replacement `ar`, only the retry event names it.
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
            VALUES ('cr0','fixture','t','thread0','worker','ar0','xr0',1,'now','later')", [])?;
        for (path, sha) in [("src/same.rs", &same), ("src/moved.rs", &moved)] {
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'cr0','native_file_read','fixture',?)",
                (key(path), json!({"complete":true,"sha256":sha}).to_string()))?;
        }
        event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({"node":"_review_1","revision":1,"retry":1,
            "previous_assignment":"ar0","failure_class":"runtime_restart"}))?;
        Ok(())
    })
    .unwrap();
    let missing = s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap();
    assert_eq!(
        missing,
        vec![json!({"path":"src/moved.rs","reason":"current complete read is missing or stale"})]
    );
    let mut packet = json!({"changed_files":{"files":[
        {"path":"src/same.rs","current_sha256":same},
        {"path":"src/moved.rs","current_sha256":now_moved}]}});
    s.read(|db| {
        cortex_core::lifecycle::completion::mark_reviewed_before(db, "t", "ar", &mut packet)
    })
    .unwrap();
    assert_eq!(packet["changed_files"]["files"][0]["reviewed_before"], true);
    assert!(packet["changed_files"]["files"][1]
        .get("reviewed_before")
        .is_none());
}

/// Reads of a replaced assignment of an execution node are not review evidence.
#[test]
fn a_replaced_execution_assignment_is_not_review_evidence() {
    let same = "a".repeat(64);
    let (_p, s, _e) = review_with_packet(json!({"files":[
        {"path":"src/same.rs","change":"written","by":["n"],"current_sha256":same}],
        "total":1,"complete":true}));
    use sha2::Digest;
    let key = format!(
        "file-read:{:x}",
        sha2::Sha256::digest("src/same.rs".as_bytes())
    );
    s.write(|db| {
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
            VALUES ('cw0','fixture','t','thread0','worker','aw0','xw0',1,'now','later')", [])?;
        db.execute("INSERT INTO runtime_requests VALUES ('t',?,'cw0','native_file_read','fixture',?)",
            (key, json!({"complete":true,"sha256":same}).to_string()))?;
        event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({"node":"n","revision":1,"retry":1,
            "previous_assignment":"aw0","failure_class":"runtime_restart"}))?;
        Ok(())
    })
    .unwrap();
    let missing = s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap();
    assert_eq!(missing.len(), 1, "{missing:?}");
}

/// A file the previous review flagged in a finding stays required in the next
/// round even when an earlier review read the same bytes: a finding names a
/// problem, so the reviewer re-checks the file after the repair. Unflagged
/// unchanged files stay skipped.
#[test]
fn a_file_the_previous_review_flagged_is_required_again() {
    let flagged = "a".repeat(64);
    let quiet = "b".repeat(64);
    let (_p, s, _e) = review_with_packet(json!({"files":[
        {"path":"src/flagged.rs","change":"written","by":["n"],"current_sha256":flagged},
        {"path":"src/quiet.rs","change":"written","by":["n"],"current_sha256":quiet}],
        "total":2,"complete":true}));
    use sha2::Digest;
    let key = |p: &str| format!("file-read:{:x}", sha2::Sha256::digest(p.as_bytes()));
    s.write(|db| {
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
            VALUES ('t',0,'_review_0','worker-code-reviewer','review','[]','[]','review','completed','ar0')", [])?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
            VALUES ('cr0','fixture','t','thread0','worker','ar0','xr0',1,'now')", [])?;
        for (path, sha) in [("src/flagged.rs", &flagged), ("src/quiet.rs", &quiet)] {
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'cr0','native_file_read','fixture',?)",
                (key(path), json!({"complete":true,"sha256":sha}).to_string()))?;
        }
        Ok(())
    })
    .unwrap();
    let mut packet = json!({
        "previous_review":{"assignment_ref":"ar0","findings":[
            {"node":"n","files":["src/flagged.rs"],"fix":"Handle the error path"}]},
        "changed_files":{"files":[
            {"path":"src/flagged.rs","current_sha256":flagged,"required":true},
            {"path":"src/quiet.rs","current_sha256":quiet,"required":true}]}});
    s.read(|db| {
        cortex_core::lifecycle::completion::mark_reviewed_before(db, "t", "ar", &mut packet)
    })
    .unwrap();
    let files = &packet["changed_files"]["files"];
    assert!(files[0].get("reviewed_before").is_none(), "{files}");
    assert_eq!(files[0]["previous_finding"], true);
    assert_eq!(files[1]["reviewed_before"], true);
    assert_eq!(
        packet["changed_files"]["coverage_at_brief"]["listed_reads_remaining"],
        1
    );
    // The stored packet carries the same marks, so the coverage check agrees.
    s.write(|db| {
        event_tx(
            db,
            "t",
            "REVIEW_PACKET",
            json!({"assignment_ref":"ar","node":"_review_1","packet":packet}),
        )
    })
    .unwrap();
    let missing = s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap();
    assert_eq!(
        missing,
        vec![json!({"path":"src/flagged.rs","reason":"current complete read is missing or stale"})]
    );
    read_completely(&s, "src/flagged.rs", &flagged);
    assert!(s
        .read(|db| review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"})))
        .unwrap()
        .is_empty());
}

#[test]
fn an_investigation_only_plan_keeps_the_coordinator() {
    let (_p, s, _, _) = reconciling("Found the gap");
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET role='worker-explorer' WHERE task_id='t' AND stage='execution'",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let only = s
        .read(|db| reconciliation::investigation_only(db, "t"))
        .unwrap();
    assert!(only);
    // A writing worker changes the investigation flag in the coordinator capsule.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET role='worker-backend-dev' WHERE task_id='t' AND stage='execution'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(!s
        .read(|db| reconciliation::investigation_only(db, "t"))
        .unwrap());
}

#[test]
fn sixty_four_steps_complete_review_rework_rereview_and_verification() {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let mut e = evidence();
    let tasks: Vec<Value> = (0..64)
        .map(|i| json!({"id":format!("step{i}"),"role":"backend-dev","objective":"Work",
            "dependencies":[],"scope":["src"],"complexity":"normal","work_kind":"implementation_backend",
            "provider":"codex-acp","model":"gpt-x","model_reason":"fixture","delivers":[]}))
        .collect();
    let plan = json!({"tasks":tasks,"verification":[["cargo","test"]]});
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'", [plan.to_string()])?;
        execution_baseline_tx(db, "t", &EvidenceSnapshot { project_digest: Some("a".repeat(64)), ignored_digest: Some("i".repeat(64)), ..Default::default() })?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
        for i in 0..64 {
            let id = format!("step{i}");
            let assignment = format!("original-{i}");
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-backend-dev','Work','[]','[\"src\"]','execution','completed',?,?)",
                (&id, &assignment, json!({"report_ref":format!("original-report-{i}"),"summary":"done"}).to_string()))?;
        }
        add_review_tx(db, "t", &e)
    }).unwrap();
    assert_eq!(state(&s), "REVIEWING");
    let claimed = scheduler::claim_ready(&s, "t", &owner, "fixture", &AllowClaims).unwrap();
    assert_eq!(claimed.len(), 1);
    let review_assignment = claimed[0].clone();
    e.artifacts.insert("review-1".into(), "e".repeat(64));
    s.write(|db| {
        bind(db, "_review_1", &review_assignment, "review-attempt-1", "review-channel-1")?;
        start_review_tx(db, "t", &review_assignment, &e)?;
        publish(db, &review_assignment, "review-1")?;
        record_result_tx(db, "t", &review_assignment, &json!({"report_ref":"review-1","summary":"fix all","verdict":"REQUEST_CHANGES","findings":[{"node":"step0","cross_cutting":true,"files":["src"],"fix":"Align all implementations"}]}), &e)?;
        release_worker(db, &review_assignment)?;
        db.execute("UPDATE capacity_reservations SET state='released',release_observation='process_exited' WHERE assignment_ref=?", [&review_assignment])?;
        review::advance_tx(db, "t")?;
        support::authorize_review_repair(db, "t")?;
        Ok(())
    }).unwrap();
    assert_eq!(state(&s), "EXECUTING");
    let mut fixed = 0;
    while fixed < 64 {
        let assignments = scheduler::claim_ready(&s, "t", &owner, "fixture", &AllowClaims).unwrap();
        assert!(
            !assignments.is_empty(),
            "scheduler stopped before all fixes were claimed: fixed={fixed}"
        );
        for assignment in assignments {
            let node: String = s
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT node_id FROM runtime_nodes WHERE task_id='t' AND assignment_ref=?",
                        [&assignment],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            let report = format!("fix-report-{fixed}");
            e.artifacts.insert(report.clone(), "f".repeat(64));
            s.write(|db| {
                bind(
                    db,
                    &node,
                    &assignment,
                    &format!("fix-attempt-{fixed}"),
                    &format!("fix-channel-{fixed}"),
                )?;
                publish(db, &assignment, &report)?;
                record_result_tx(
                    db,
                    "t",
                    &assignment,
                    &json!({"report_ref":report,"summary":"fixed","checks":[]}),
                    &e,
                )?;
                release_worker(db, &assignment)
            })
            .unwrap();
            fixed += 1;
        }
    }
    assert_eq!(fixed, 64);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "REVIEWING");
    let claimed = scheduler::claim_ready(&s, "t", &owner, "fixture", &AllowClaims).unwrap();
    assert_eq!(claimed.len(), 1);
    let review_assignment = claimed[0].clone();
    e.artifacts.insert("review-2".into(), "d".repeat(64));
    s.write(|db| {
        bind(
            db,
            "_review_2",
            &review_assignment,
            "review-attempt-2",
            "review-channel-2",
        )?;
        start_review_tx(db, "t", &review_assignment, &e)?;
        publish(db, &review_assignment, "review-2")?;
        record_result_tx(
            db,
            "t",
            &review_assignment,
            &json!({"report_ref":"review-2","summary":"approved","verdict":"APPROVE","checks":[]}),
            &e,
        )?;
        release_worker(db, &review_assignment)?;
        review::advance_tx(db, "t")?;
        retain_check_tx(
            db,
            "t",
            &owner,
            "verify-1",
            &["cargo".into(), "test".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(0),
                receipt_ref: "receipt-1".into(),
            },
            &e,
        )?;
        assert!(record_verification_tx(db, "t", &["verify-1".into()], &e)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "RECONCILING");
}

/// A re-review after a repair cycle is scoped and converges (owner store
/// 2026-12-11: 12 plan revisions, every repair cycle reviewed afresh in full, and
/// each new reviewer found different problems in code earlier reviews had passed).
/// The packet carries the prior findings by id and the repair delta with its
/// digest, `REVIEW_STARTED` records both, a new finding about unchanged reviewed
/// code is a non-blocking follow-up note unless it is a confirmed defect with
/// evidence, and a re-review with only such notes proceeds like an approval.
fn rereview_fixture() -> (Project, Store, EvidenceSnapshot, Value) {
    let (p, s, mut e, _o) = executed();
    e.artifacts.insert("review".into(), "e".repeat(64));
    let (old, new, quiet, other, added) = (
        "1".repeat(64),
        "2".repeat(64),
        "3".repeat(64),
        "4".repeat(64),
        "5".repeat(64),
    );
    use sha2::Digest;
    let key = |p: &str| format!("file-read:{:x}", sha2::Sha256::digest(p.as_bytes()));
    s.write(|db| {
        // The earlier review cycle: completed, it requested changes to one file and
        // read the others completely at the bytes they still have.
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref,result_json)
            VALUES ('t',0,'_review_0','worker-code-reviewer','review','[]','[]','review','completed','ar0',?)",
            [json!({"verdict":"REQUEST_CHANGES","report_ref":"review0","findings":[
                {"node":"n","files":["src/flagged.rs"],"fix":"Handle the error path","cross_cutting":false}]}).to_string()])?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
            VALUES ('cr0','fixture','t','thread0','worker','ar0','xr0',1,'now')", [])?;
        for (path, sha) in [("src/flagged.rs", &old), ("src/quiet.rs", &quiet), ("src/other.rs", &other)] {
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'cr0','native_file_read','fixture',?)",
                (key(path), json!({"complete":true,"sha256":sha}).to_string()))?;
        }
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"ar0","node":"_review_0","packet":{
            "changed_files":{"files":[
                {"path":"src/flagged.rs","current_sha256":old,"required":true},
                {"path":"src/quiet.rs","current_sha256":quiet,"required":true},
                {"path":"src/other.rs","current_sha256":other,"required":true}],"complete":true}}}))?;
        bind(db, "_review_1", "ar", "xr", "cr")?;
        db.execute("UPDATE trusted_channels SET assignment_id='ar' WHERE channel_id='cr'", [])?;
        Ok(())
    })
    .unwrap();
    let mut packet = json!({
        "previous_review":{"assignment_ref":"ar0","findings":[
            {"node":"n","files":["src/flagged.rs"],"fix":"Handle the error path"}]},
        "changed_files":{"complete":true,"files":[
            {"path":"src/flagged.rs","change":"modified","current_sha256":new,"required":true},
            {"path":"src/quiet.rs","change":"modified","current_sha256":quiet,"required":true},
            {"path":"src/other.rs","change":"modified","current_sha256":other,"required":true},
            {"path":"src/added.rs","change":"added","current_sha256":added,"required":true}]},
        "read_scope":["**"],"read_scope_covers_change":true,"outside_read_scope":[]});
    s.read(|db| {
        cortex_core::lifecycle::completion::mark_reviewed_before(db, "t", "ar", &mut packet)
    })
    .unwrap();
    s.write(|db| {
        event_tx(
            db,
            "t",
            "REVIEW_PACKET",
            json!({"assignment_ref":"ar","node":"_review_1","packet":packet}),
        )?;
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")
    })
    .unwrap();
    read_completely(&s, "src/flagged.rs", &new);
    read_completely(&s, "src/added.rs", &added);
    (p, s, e, packet)
}
fn latest_payload(s: &Store, kind: &str) -> Value {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id DESC LIMIT 1",
            [kind],
            |r| r.get::<_, String>(0),
        )?)
    })
    .map(|raw| serde_json::from_str(&raw).unwrap())
    .unwrap()
}
fn review_result(s: &Store) -> Value {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT result_json FROM runtime_nodes WHERE task_id='t' AND node_id='_review_1'",
            [],
            |r| r.get::<_, String>(0),
        )?)
    })
    .map(|raw| serde_json::from_str(&raw).unwrap())
    .unwrap()
}

#[test]
fn a_rereview_is_scoped_to_prior_findings_and_the_repair_delta() {
    let (_p, s, _e, packet) = rereview_fixture();
    let rereview = &packet["rereview"];
    assert_eq!(
        rereview["prior_findings"][0]["id"], "0:_review_0:1",
        "{rereview}"
    );
    assert_eq!(rereview["prior_reviews"][0]["assignment_ref"], "ar0");
    let delta = rereview["delta"]["paths"].as_array().unwrap();
    let reasons: Vec<(&str, &str)> = delta
        .iter()
        .map(|d| (d["path"].as_str().unwrap(), d["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("src/flagged.rs", "previous_finding"),
            ("src/added.rs", "not_reviewed_before")
        ]
    );
    assert_eq!(delta[0]["previous_sha256"], "1".repeat(64));
    assert_eq!(delta[0]["current_sha256"], "2".repeat(64));
    assert_eq!(rereview["delta"]["reviewed_unchanged_files"], 2);
    let files = &packet["changed_files"]["files"];
    assert_eq!(files[0]["repair_delta"], true);
    assert_eq!(files[1]["reviewed_before"], true);
    assert!(files[1].get("repair_delta").is_none());
    // The review's binding event records exactly what it covers.
    let started = latest_payload(&s, "REVIEW_STARTED");
    assert_eq!(
        started["rereview"]["prior_findings"],
        json!(["0:_review_0:1"])
    );
    assert_eq!(
        started["rereview"]["delta_digest"],
        rereview["delta"]["digest"]
    );
    assert_eq!(started["rereview"]["delta_paths"], 2);
}

#[test]
fn a_rereview_finding_about_unchanged_reviewed_code_is_a_follow_up_note() {
    let (_p, s, e, _packet) = rereview_fixture();
    s.write(|db| {
        record_result_tx(db, "t", "ar", &json!({"report_ref":"review","summary":"Needs work","checks":[],
            "verdict":"REQUEST_CHANGES","findings":[
                {"node":"n","files":["src/quiet.rs"],"fix":"Rename the helper","cross_cutting":false},
                {"node":"n","files":["src/added.rs"],"fix":"Validate the new input","cross_cutting":false},
                {"node":"n","files":["src/other.rs"],"fix":"The repaired caller now passes None here",
                 "cross_cutting":false,"blocking_defect":{"kind":"correctness",
                 "evidence":"src/flagged.rs:12 now calls parse(None); src/other.rs:40 unwraps it"}}]}), &e)?;
        review::advance_tx(db, "t")
    })
    .unwrap();
    let late = latest_payload(&s, "REVIEW_LATE_FINDINGS");
    assert_eq!(late["disposition"], "repair_blocking_only", "{late}");
    assert_eq!(late["late_findings"].as_array().unwrap().len(), 1);
    assert_eq!(late["late_findings"][0]["files"], json!(["src/quiet.rs"]));
    assert_eq!(late["rereview"]["prior_findings"], json!(["0:_review_0:1"]));
    let result = review_result(&s);
    assert_eq!(result["verdict"], "REQUEST_CHANGES");
    let blocking: Vec<&str> = result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["files"][0].as_str().unwrap())
        .collect();
    assert_eq!(blocking, vec!["src/added.rs", "src/other.rs"]);
    assert_eq!(result["late_findings"][0]["fix"], "Rename the helper");
    assert_ne!(state(&s), "VERIFYING");
}

#[test]
fn a_rereview_with_only_late_findings_proceeds_like_an_approval() {
    let (_p, s, e, _packet) = rereview_fixture();
    s.write(|db| {
        record_result_tx(db, "t", "ar", &json!({"report_ref":"review","summary":"Style notes","checks":[],
            "verdict":"REQUEST_CHANGES","findings":[
                {"node":"n","files":["src/quiet.rs","src/other.rs"],"fix":"Split the module","cross_cutting":false}]}), &e)?;
        review::advance_tx(db, "t")
    })
    .unwrap();
    let result = review_result(&s);
    assert_eq!(result["verdict"], "APPROVE", "{result}");
    assert_eq!(result["submitted_verdict"], "REQUEST_CHANGES");
    assert_eq!(result["findings"], json!([]));
    assert_eq!(
        latest_payload(&s, "REVIEW_LATE_FINDINGS")["disposition"],
        "approved_with_follow_up"
    );
    assert_eq!(state(&s), "VERIFYING");
}

/// A first review has no earlier review to scope it: nothing is late.
#[test]
fn a_first_review_has_no_rereview_scope() {
    let (_p, s, _e) = review_with_packet(json!({"files":[
        {"path":"src/a.rs","change":"written","by":["n"],"current_sha256":"a".repeat(64),"required":true}],
        "total":1,"complete":true}));
    let mut packet = json!({"changed_files":{"files":[
        {"path":"src/a.rs","current_sha256":"a".repeat(64),"required":true}]}});
    s.read(|db| {
        cortex_core::lifecycle::completion::mark_reviewed_before(db, "t", "ar", &mut packet)
    })
    .unwrap();
    assert!(packet.get("rereview").is_none(), "{packet}");
    let findings = [json!({"node":"n","files":["src/a.rs"],"fix":"x"})];
    let (blocking, late) = review::rereview::partition(&packet, &findings);
    assert_eq!((blocking.len(), late.len()), (1, 0));
}

/// A review whose required-file gap spans `gap` files beyond its list, advanced once:
/// the runtime schedules its coverage slices.
fn coverage_gap_review(gap: i64) -> (Project, Store, OwnerEpoch) {
    let hash = "c".repeat(64);
    let changed = json!({"files":[{"path":"src/a.rs","change":"modified","by":["n"],"required":true,
        "current_sha256":hash}],"total":gap + 1,"complete":true,"attribution_complete":true,"required":gap + 1,
        "more":{"count":gap,"required":gap,"by_folder":[{"folder":"gen","files":gap}]}});
    let (p, s, mut e, owner) = executed();
    e.artifacts.insert("review".into(), "e".repeat(64));
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        db.execute("UPDATE trusted_channels SET assignment_id='ar' WHERE channel_id='cr'", [])?;
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"ar","node":"_review_1",
            "packet":{"changed_files":changed,"read_scope":["**"],"read_scope_covers_change":true,"outside_read_scope":[]}}))?;
        Ok(())
    })
    .unwrap();
    read_completely(&s, "src/a.rs", &hash);
    approve(&s, &e).unwrap();
    s.write(|db| {
        // The producer has reported. Retire its process as well as the
        // reviewer before asking the driver to settle the whole group.
        release_worker(db, "a")?;
        release_worker(db, "ar")?;
        review::advance_tx(db, "t")
    })
    .unwrap();
    (p, s, owner)
}
fn reruns(s: &Store) -> Vec<Value> {
    s.read(|db| {
        let mut statement = db.prepare(
            "SELECT payload_json FROM runtime_events WHERE type='REVIEW_RERUN' ORDER BY id",
        )?;
        let rows = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect())
    })
    .unwrap()
}
fn finish_slice(s: &Store, node: &str, result: Value) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id='t' AND node_id=?",
            (result.to_string(), node),
        )?;
        review::advance_tx(db, "t")
    })
    .unwrap();
}
fn coverage_result(node: &str, gap: i64) -> Value {
    json!({"verdict":"INCOMPLETE","reviewer_verdict":"APPROVE","review_partial_coverage":true,
        "report_ref":format!("report-{node}"),
        "not_covered":[{"item":"Required changed files beyond the review list",
            "blocker":"tool_unavailable","required_files":gap,"reason":format!("{gap} required changed files were not listed")}]})
}

#[test]
fn resumed_coverage_slice_uses_current_reads_instead_of_the_previous_gap() {
    let (_p, s, _) = coverage_gap_review(450);
    let node = "_review_3";
    let old = "Follow-up review. The previous review (_review_1, report review) could not reach these parts of the change with its tools:\n- src/a.rs (unread)\nRead every listed required file.";
    let objective = s.write(|db| {
        let fresh: String = db.query_row(
            "SELECT objective FROM runtime_nodes WHERE task_id='t' AND node_id=?",
            [node], |r| r.get(0),
        )?;
        assert!(fresh.contains("part 2 of 3"));
        assert!(fresh.contains("reviewed_before") && fresh.contains("next_step"));
        assert!(!fresh.contains("Read every listed required file"));
        bind(db, node, "slice", "attempt-slice", "channel-slice")?;
        db.execute("UPDATE runtime_nodes SET objective=? WHERE task_id='t' AND node_id=?", (old, node))?;
        db.execute("UPDATE delegation_provisioning SET role_id='worker-code-reviewer' WHERE idempotency_key='slice'", [])?;
        db.execute("UPDATE trusted_channels SET assignment_id='slice' WHERE channel_id='channel-slice'", [])?;
        let mut packet = json!({"changed_files":{"files":[
            {"path":"src/a.rs","required":true,"current_sha256":"c".repeat(64)},
            {"path":"src/b.rs","required":true,"current_sha256":"d".repeat(64)}]},
            "previous_review":{"report_id":"review","not_covered":[{"item":"src/a.rs (unread)"}]}});
        mark_reviewed_before(db, "t", "slice", &mut packet)?;
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"slice","node":node,"packet":packet}))?;
        event_tx(db, "t", "REVIEW_STARTED", json!({"assignment_ref":"slice","node":node,"revision":1}))?;
        Ok(fresh)
    }).unwrap();
    let identity = cortex_core::channels::Identity {
        task: "t".into(),
        attempt: "attempt-slice".into(),
        principal: "thread".into(),
        epoch: 1,
        role: "worker".into(),
        profile: Some("worker-code-reviewer".into()),
        stage: Some("review".into()),
        read_only: true,
        assignment: Some("slice".into()),
        session: Some("es-attempt-slice".into()),
    };
    s.read(|db| {
        for full in [false, true] {
            let view =
                cortex_core::recovery_context::reviewer_snapshot(db, &identity, full)?.unwrap();
            assert_eq!(view["review_objective"], objective);
            assert_eq!(view["review_packet"]["status"], "current");
            if full {
                let packet = &view["review_packet"]["packet"];
                assert_eq!(packet["changed_files"]["files"][0]["reviewed_before"], true);
                assert_ne!(packet["changed_files"]["files"][1]["reviewed_before"], true);
                assert_eq!(
                    packet["previous_review"]["not_covered"][0]["item"],
                    "src/a.rs (unread)"
                );
            }
        }
        assert_eq!(
            review::effective_review_objective(db, "t", "_review_1", old)?,
            old
        );
        Ok(())
    })
    .unwrap();
}

/// Measured 2026-12-11: coverage slices of one review ran one at a time. A gap of
/// several 200-file packets is now covered by up to three parallel slices, each a
/// separate independent reviewer; the scheduler admits them together, and the
/// review settles only when every slice finished.
#[test]
fn a_multi_packet_coverage_gap_is_reviewed_by_parallel_slices() {
    let (_p, s, owner) = coverage_gap_review(450);
    let group = reruns(&s);
    assert_eq!(group.len(), 3, "{group:?}");
    for (index, slice) in group.iter().enumerate() {
        assert_eq!(slice["coverage_chunk"], true);
        assert_eq!(slice["slice_group"], "_review_1@1");
        assert_eq!(slice["group_index"], index as i64);
        assert_eq!(slice["group_size"], 3);
        assert_eq!(slice["required_gap"], 450);
        assert_eq!(slice["slice"], index as i64 + 1);
    }
    assert_eq!(state(&s), TaskState::Reviewing.as_str());
    // The three slices are admitted at once: no review slot serializes them.
    let claimed = scheduler::claim_ready(&s, "t", &owner, "fixture", &AllowClaims).unwrap();
    assert_eq!(claimed.len(), 3, "{claimed:?}");
    let nodes: Vec<String> = group
        .iter()
        .map(|g| g["rerun"].as_str().unwrap().to_owned())
        .collect();
    // One finished slice settles nothing while the others still run.
    finish_slice(&s, &nodes[0], coverage_result(&nodes[0], 10));
    assert_eq!(reruns(&s).len(), 3);
    assert_eq!(state(&s), TaskState::Reviewing.as_str());
    finish_slice(
        &s,
        &nodes[1],
        json!({"verdict":"APPROVE","report_ref":"report-b","checks":[]}),
    );
    assert_eq!(reruns(&s).len(), 3);
    // The last slice completes the group: the uncovered shares add up to the next gap.
    finish_slice(&s, &nodes[2], coverage_result(&nodes[2], 5));
    let after = reruns(&s);
    assert_eq!(after.len(), 4, "{after:?}");
    assert_eq!(after[3]["required_gap"], 15);
    assert!(
        after[3].get("slice_group").is_none(),
        "one packet: one slice"
    );
    let merged: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='REVIEW_SLICES_MERGED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(merged["verdict"], "INCOMPLETE");
    assert_eq!(merged["required_gap"], 15);
    assert_eq!(merged["slices"].as_array().unwrap().len(), 3);
    assert_eq!(state(&s), TaskState::Reviewing.as_str());
}

/// Every slice must approve its share before the group approves; a change request
/// of any slice wins and carries the findings of every slice.
#[test]
fn parallel_slices_merge_their_verdicts_and_findings() {
    let (_p, s, _owner) = coverage_gap_review(450);
    let nodes: Vec<String> = reruns(&s)
        .iter()
        .map(|g| g["rerun"].as_str().unwrap().to_owned())
        .collect();
    let approve_all = |s: &Store| {
        for node in &nodes {
            finish_slice(
                s,
                node,
                json!({"verdict":"APPROVE","report_ref":format!("report-{node}"),"checks":[]}),
            );
        }
    };
    approve_all(&s);
    assert_eq!(state(&s), TaskState::Verifying.as_str());

    let (_p, s, _owner) = coverage_gap_review(450);
    let changes = |node: &str, file: &str| {
        json!({"verdict":"REQUEST_CHANGES","report_ref":format!("report-{node}"),
            "findings":[{"node":"n","files":[file],"fix":format!("Fix {file}")}]})
    };
    finish_slice(&s, &nodes[0], changes(&nodes[0], "src/a.rs"));
    finish_slice(
        &s,
        &nodes[1],
        json!({"verdict":"APPROVE","report_ref":"report-b","checks":[]}),
    );
    finish_slice(&s, &nodes[2], changes(&nodes[2], "src/b.rs"));
    assert_ne!(state(&s), TaskState::Verifying.as_str());
    assert_ne!(state(&s), TaskState::Reviewing.as_str());
    let recorded: Value = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE json_extract(result_json,'$.merged_slices') IS NOT NULL",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap();
    assert_eq!(recorded["verdict"], "REQUEST_CHANGES");
    let mut files: Vec<&str> = recorded["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["files"][0].as_str().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["src/a.rs", "src/b.rs"]);
    assert_eq!(recorded["merged_slices"].as_array().unwrap().len(), 3);
}

/// A failed coverage slice is part of the same mandatory review decision even
/// when its row is not the newest one. Reordering the failed member and the
/// completion callbacks must leave the uncovered share (and its evidence)
/// unchanged.
#[test]
fn parallel_slice_failed_member_is_order_independent_and_preserves_coverage() {
    for failed_index in 0..3 {
        let (_p, s, _owner) = coverage_gap_review(450);
        let nodes: Vec<String> = reruns(&s)
            .iter()
            .map(|g| g["rerun"].as_str().unwrap().to_owned())
            .collect();
        s.write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='failed',result_json=NULL WHERE task_id='t' AND node_id=?",
                [&nodes[failed_index]],
            )?;
            Ok(())
        })
        .unwrap();
        // Complete siblings in reverse order, so neither insertion nor callback
        // order can choose the representative or hide the failure.
        for index in (0..3).rev() {
            if index != failed_index {
                finish_slice(
                    &s,
                    &nodes[index],
                    json!({"verdict":"APPROVE","report_ref":format!("report-{index}"),"checks":[]}),
                );
            }
        }
        let merged: Value = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT result_json FROM runtime_nodes WHERE json_extract(result_json,'$.merged_slices') IS NOT NULL",
                    [],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap();
        assert_eq!(
            merged["verdict"], "INCOMPLETE",
            "failed slice {failed_index}"
        );
        assert_eq!(merged["review_partial_coverage"], true);
        assert_eq!(merged["not_covered"][0]["required_files"], 150);
    }
}

/// The packets of parallel slices list disjoint shares of the required files not yet
/// reviewed, and together they list every one of them.
#[test]
fn parallel_slice_packets_list_disjoint_shares() {
    let (_p, s, _owner) = coverage_gap_review(450);
    let nodes: Vec<String> = reruns(&s)
        .iter()
        .map(|g| g["rerun"].as_str().unwrap().to_owned())
        .collect();
    let mut hashes = std::collections::BTreeMap::new();
    s.write(|db| {
        for n in 0..450 {
            let path = format!("gen/{n}.rs");
            let sha = format!("{:064x}", n + 1);
            event_tx(
                db,
                "t",
                "NATIVE_PROJECT_WRITTEN",
                json!({"channel_id":"c","path":path,"sha256":sha}),
            )?;
            hashes.insert(path, sha);
        }
        Ok(())
    })
    .unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let mut listed_total = 0;
    for node in &nodes {
        let packet = s
            .write(|db| reconciliation::review_packet_tx(db, "t", node, None, None, &hashes))
            .unwrap();
        let changed = &packet["changed_files"];
        assert_eq!(changed["parallel_slice"]["of"], 3, "{changed}");
        let listed: Vec<String> = changed["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["required"] == true)
            .map(|f| f["path"].as_str().unwrap().to_owned())
            .filter(|p| p.starts_with("gen/"))
            .collect();
        listed_total += listed.len();
        for path in listed {
            assert!(seen.insert(path.clone()), "{path} listed by two slices");
        }
        let unlisted = changed["more"]["required"].as_i64().unwrap_or(0);
        listed_total += unlisted as usize;
    }
    assert_eq!(listed_total, 450);
    assert!(
        seen.len() > 300,
        "each slice lists its own share: {}",
        seen.len()
    );
}

/// Ready execution steps with disjoint scopes are claimed together: no worker limit,
/// write lease or writer reservation serializes them; only a real dependency waits.
#[test]
fn ready_steps_with_disjoint_scopes_are_claimed_at_once() {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let plan = json!({"tasks":[],"verification":[["cargo","test"]]});
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'", [plan.to_string()])?;
        execution_baseline_tx(db, "t", &EvidenceSnapshot { project_digest: Some("a".repeat(64)), ignored_digest: Some("i".repeat(64)), ..Default::default() })?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
        for (id, scope, deps) in [
            ("api", "crates/api", "[]"),
            ("ui", "packages/ui", "[]"),
            ("docs", "docs", "[]"),
            ("same", "crates/api/src", "[]"),
            ("after", "scripts", "[\"api\"]"),
        ] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-backend-dev','Work',?,?,'execution','pending',NULL,NULL)",
                (id, deps, json!([scope]).to_string()))?;
        }
        Ok(())
    })
    .unwrap();
    let claimed = scheduler::claim_ready(&s, "t", &owner, "fixture", &AllowClaims).unwrap();
    let running: Vec<String> = s
        .read(|db| {
            let mut statement = db.prepare(
                "SELECT node_id FROM runtime_nodes WHERE task_id='t' AND status='running' ORDER BY node_id",
            )?;
            let rows = statement.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap();
    // The overlapping step waits for the holder of its files, the dependent for its input.
    assert_eq!(claimed.len(), 3, "{running:?}");
    assert!(running.contains(&"ui".to_owned()) && running.contains(&"docs".to_owned()));
    assert!(!running.contains(&"after".to_owned()));
    assert_eq!(
        running
            .iter()
            .filter(|n| *n == "api" || *n == "same")
            .count(),
        1
    );
}

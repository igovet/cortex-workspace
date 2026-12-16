//! Exercise the same persisted receipts through the runtime gates and the
//! workspace projection. Reopening the store must never authorize a second call.
mod support;

use cortex_core::{
    lifecycle::{
        automatic::{self, ConsultationAdmission},
        completion::{complete_tx, EvidenceSnapshot},
        domain,
        effects::{assess, Purpose, Verdict},
        event_tx, request_tx, TaskMachine,
    },
    projections::task_detail,
    CoreResult,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::Project;

const HISTORY: usize = 33;

fn unknown(call: &str) -> Value {
    json!({"tool_call_ref":call,"settled":true,"complete":false,
        "failure":"outcome_not_recorded","outcome":"unknown",
        "settlement_evidence":"supervisor_and_process_group_gone"})
}

fn retired_commands(project: &Project) -> i64 {
    let store = prior_commands(project);
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='t'", [])?;
            event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":2}))
        })
        .unwrap()
}

fn prior_commands(project: &Project) -> cortex_core::Store {
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",[project.0.to_str()])?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('session',?,'t','{}','{}','[]','now',NULL)",[project.0.to_str()])?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at)
            VALUES ('task','p','Description',1,'execution','now')",[])?;
        db.execute("INSERT INTO workspace_executions VALUES ('execution','task','t','session',1,1,'now')",[])?;
        db.execute("UPDATE runtime_tasks SET revision=1, state='EXECUTING' WHERE task_id='t'",[])?;
        event_tx(db,"t","ASSIGNMENT_CREATED",json!({"revision":1,"assignment_ref":"old"}))?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at,revoked_at)
            VALUES ('old','hash','t','thread','worker','old-x','old',1,'now','now')",[])?;
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
            VALUES ('old','t','old-x','worker-backend-dev','ready','terminated','old',1,'now','now')",[])?;
        db.execute("INSERT INTO capacity_reservations VALUES ('old','engine','t','old','old-x','worker','released','now','now','process_exited')",[])?;
        // A whole page of retired effects precedes the current one.
        for n in 0..HISTORY {
            request_tx(db,"t","old",&format!("key-{n}"),"outside_command",&json!({"argv":["append",n.to_string()]}),
                || Ok(unknown(&format!("old-{n}"))))?;
        }
        assert_eq!(automatic::settle_unknown_effects_tx(db,"t")?.len(),HISTORY);
        Ok(())
    }).unwrap();
    store
}

fn check_gates(
    db: &Transaction<'_>,
    project: &Project,
    plan: i64,
    current: bool,
    running: bool,
) -> CoreResult<()> {
    let boot = assess(db, "t", Purpose::Boot)?;
    if running {
        assert_eq!(boot, Verdict::Blocked);
        assert_eq!(
            automatic::require_settled_execution(db, "t")
                .unwrap_err()
                .code(),
            "native_outside_outcome_unknown"
        );
    } else {
        assert_eq!(boot, Verdict::Clear);
        automatic::require_settled_execution(db, "t")?;
    }
    assert_eq!(
        automatic::has_unsettled_execution_effects(db, "t")?,
        running
    );
    let expected = if current {
        Verdict::Blocked
    } else {
        Verdict::Historical { count: HISTORY }
    };
    assert_eq!(assess(db, "t", Purpose::Recovery)?, expected);
    assert_eq!(
        assess(db, "t", Purpose::Completion { before: plan + 1 })?,
        expected
    );
    assert_eq!(
        assess(db, "t", Purpose::Completion { before: plan })?,
        Verdict::Blocked
    );
    assert_eq!(assess(db, "t", Purpose::Replay)?, Verdict::Blocked);
    assert_eq!(assess(db, "t", Purpose::Delivery)?, Verdict::Blocked);
    assert_eq!(
        assess(db, "t", Purpose::AcceptedPlanHandoff { before: plan + 1 })?,
        expected
    );
    assert_eq!(assess(db, "t", Purpose::Audit)?, Verdict::Blocked);
    assert_eq!(assess(db, "t", Purpose::CommandSettlement)?, boot);
    let card = task_detail(db, "p", project.0.to_str().unwrap(), "task")?.unwrap();
    assert_eq!(
        card.orchestration_waits
            .iter()
            .filter(|w| w.reason == "effect_uncertain")
            .count(),
        usize::from(current)
    );
    // A historical verdict alone cannot certify completion without review.
    db.execute_batch("SAVEPOINT certification; UPDATE runtime_tasks SET state='RECONCILING', synthesis='Done' WHERE task_id='t'")?;
    assert_eq!(
        complete_tx(db, "t", &EvidenceSnapshot::default())
            .unwrap_err()
            .code(),
        "completion_effect_unsettled"
    );
    db.execute_batch("ROLLBACK TO certification; RELEASE certification")?;
    let audit = automatic::unknown_effects(db, "t")?;
    assert_eq!(audit.len(), 32);
    assert!(audit.iter().all(|effect| effect["actor"] == "old"));
    Ok(())
}

#[test]
fn ready_plan_handoff_requires_exact_recorded_historical_command_settlement() {
    use cortex_core::{channels::{self, Principal}, lifecycle::plan};

    let project = Project::new();
    let accepted = retired_commands(&project);
    let store = project.open();
    store.write(|db| {
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'", [], |row| {
            Ok(cortex_core::ownership::OwnerEpoch { owner:row.get(0)?, epoch:row.get(1)? })
        })?;
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        let coordinator = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
        channels::bind_session_tx(db, &coordinator, "new-session")?;
        let attempt = channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)?.attempt;
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY' WHERE task_id='t'", [])?;
        request_tx(db, "t", &coordinator.channel_id, "submit", "plan_submit", &Value::Null,
            || Ok(json!({"state":"PLAN_READY","revision":2})))?;

        let handoff = || plan::handoff_coordinator_tx(db, "t", &owner, 2, &coordinator.channel_id, &attempt);
        db.execute_batch("SAVEPOINT missing_uncertainty;
            DELETE FROM runtime_events WHERE task_id='t' AND type='RUNTIME_UNCERTAINTY_RECORDED'")?;
        assert!(!handoff()?);
        db.execute_batch("ROLLBACK TO missing_uncertainty; RELEASE missing_uncertainty")?;
        db.execute_batch("SAVEPOINT late_uncertainty")?;
        db.execute(
            "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
             SELECT task_id,type,actor,payload_json,created_at FROM runtime_events
             WHERE task_id='t' AND type='RUNTIME_UNCERTAINTY_RECORDED' AND id < ?",
            [accepted],
        )?;
        db.execute(
            "DELETE FROM runtime_events
             WHERE task_id='t' AND type='RUNTIME_UNCERTAINTY_RECORDED' AND id < ?",
            [accepted],
        )?;
        assert!(!handoff()?);
        db.execute_batch("ROLLBACK TO late_uncertainty; RELEASE late_uncertainty")?;
        db.execute_batch("SAVEPOINT unsettled_command;
            UPDATE runtime_requests SET result_json=json_set(result_json,'$.settled',json('false'))
            WHERE task_id='t' AND actor='old' AND request_key='key-0'")?;
        assert!(!handoff()?);
        db.execute_batch("ROLLBACK TO unsettled_command; RELEASE unsettled_command")?;

        assert_eq!(assess(db, "t", Purpose::Delivery)?, Verdict::Blocked);
        assert!(handoff()?);
        assert!(plan::coordinator_handed_off(db, "t", &coordinator.channel_id)?);
        let audit = automatic::unknown_effects(db, "t")?;
        assert_eq!(audit.len(), 32);
        assert!(audit.iter().all(|effect| effect["actor"] == "old"));
        Ok(())
    }).unwrap();
}

#[test]
fn a_fenced_non_idempotent_call_requires_reverification_before_replay() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    let payload = json!({"operation":"append"});
    store
        .write(|db| {
            request_tx(
                db,
                "t",
                "worker",
                "append",
                "external_call",
                &payload,
                || Ok(json!({})),
            )?;
            assert_eq!(assess(db, "t", Purpose::Boot)?, Verdict::Blocked);
            assert_eq!(assess(db, "t", Purpose::Replay)?, Verdict::Blocked);
            assert_eq!(automatic::settle_unknown_effects_tx(db, "t")?.len(), 1);
            Ok(())
        })
        .unwrap();
    drop(store);
    for _ in 0..2 {
        project
            .open()
            .write(|db| {
                assert_eq!(assess(db, "t", Purpose::Boot)?, Verdict::Clear);
                assert_eq!(assess(db, "t", Purpose::Recovery)?, Verdict::Clear);
                assert_eq!(assess(db, "t", Purpose::Replay)?, Verdict::Blocked);
                assert!(automatic::settle_unknown_effects_tx(db, "t")?.is_empty());
                let cached = request_tx(
                    db,
                    "t",
                    "worker",
                    "append",
                    "external_call",
                    &payload,
                    || panic!("duplicate external call"),
                )?;
                assert_eq!(cached["outcome"], "unknown");
                assert_eq!(cached["settled_by"], "runtime_reverify");
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn command_process_exit_and_outcome_diverge_across_two_restarts() {
    let project = Project::new();
    let plan = retired_commands(&project);
    let payload = json!({"argv":["append","current"]});
    let pending = json!({"complete":true,"tool_call_ref":"current","reply":{"isError":false,
        "structuredContent":{"tool_call_ref":"current","complete":false,"settled":false}}});
    // Same request key as a historical command, different principal.
    project
        .open()
        .write(|db| {
            check_gates(db, &project, plan, false, false)?;
            request_tx(db, "t", "new", "key-0", "outside_command", &payload, || {
                event_tx(
                    db,
                    "t",
                    "COMMAND_DISPATCHED",
                    json!({"tool_call_ref":"current"}),
                )?;
                Ok(pending.clone())
            })?;
            check_gates(db, &project, plan, true, true)?;
            assert_eq!(
                automatic::settle_unknown_effects_tx(db, "t")
                    .unwrap_err()
                    .code(),
                "native_command_outcome_pending"
            );
            Ok(())
        })
        .unwrap();

    for (before, after) in [
        (pending, unknown("current")),
        (
            unknown("current"),
            json!({"tool_call_ref":"current","settled":true,"complete":true,"exit_code":1}),
        ),
    ] {
        project.open().write(|db| {
            let running = before["settled"] != true;
            check_gates(db,&project,plan,true,running)?;
            assert_eq!(request_tx(db,"t","new","key-0","outside_command",&payload,|| panic!("command dispatched twice"))?,before);
            assert_eq!(request_tx(db,"t","new","key-0","outside_command",&json!({"argv":["changed"]}),|| panic!("payload conflict admitted")).unwrap_err().code(),"payload_conflict");
            assert_eq!(db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor='new' AND request_key='key-0'",[after.to_string()])?,1);
            let current = automatic::settle_unknown_effects_tx(db,"t")?;
            if running {
                assert_eq!(current.len(),1);
                assert_eq!(current[0]["actor"],"new");
                assert_eq!(current[0]["tool_call_ref"],"current");
            } else {
                assert!(current.is_empty());
            }
            check_gates(db,&project,plan,running,false)?;
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='COMMAND_DISPATCHED'",[],|r| r.get::<_,i64>(0))?,1);
            assert_eq!(request_tx(db,"t","old","key-0","outside_command",&json!({"argv":["append","0"]}),|| panic!("retired command replayed"))?,unknown("old-0"));
            Ok(())
        }).unwrap();
    }
}

#[test]
fn missing_history_bindings_restore_the_wait_and_prevent_recovery() {
    let project = Project::new();
    let plan = retired_commands(&project);
    project.open().write(|db| {
        for invalid in [
            "UPDATE delegation_provisioning SET owner_epoch=2 WHERE channel_id='old'",
            "UPDATE trusted_channels SET revoked_at=NULL WHERE channel_id='old'",
            "UPDATE runtime_requests SET result_json=json_set(result_json,'$.tool_call_ref','old-0') WHERE request_key='key-32'",
            "DELETE FROM runtime_events WHERE type='RUNTIME_UNCERTAINTY_RECORDED' AND json_array_length(payload_json,'$.effects')=1",
        ] {
            db.execute_batch("SAVEPOINT invalid_history")?;
            assert_eq!(db.execute(invalid,[])?,1);
            check_gates(db,&project,plan,true,false)?;
            db.execute_batch("ROLLBACK TO invalid_history; RELEASE invalid_history")?;
        }
        check_gates(db,&project,plan,false,false)
    }).unwrap();
}

#[test]
fn technical_consultation_retries_only_past_retired_uncertainty() {
    for mixed in [false, true] {
        let project = Project::new();
        retired_commands(&project);
        project.open().write(|db| {
            if mixed {
                db.execute("INSERT INTO runtime_requests VALUES ('t','key-0','new','command_run','-',?)",[unknown("current").to_string()])?;
            }
            domain::stop_tx(db,"t","project_unobservable_too_many_paths")?;
            Ok(())
        }).unwrap();
        project
            .open()
            .write(|db| {
                support::coordinator_repairs_recovery(db, "t")?;
                Ok(())
            })
            .unwrap();
        project.open().read(|db| {
            let receipt:Value=serde_json::from_str(&db.query_row("SELECT payload_json FROM runtime_events
                WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED' ORDER BY id DESC LIMIT 1",[],|row| row.get::<_,String>(0))?)?;
            if mixed {
                assert_eq!(receipt["decision"],"unavailable");
                assert_eq!(receipt["reason"],"consultation_effects_uncertain");
                assert_eq!(receipt["uncertainty"].as_array().unwrap().len(),1);
                assert_eq!(receipt["uncertainty"][0]["actor"],"new");
            } else {
                assert_eq!(receipt["decision"],"retry");
                assert_eq!(receipt["uncertainty"],json!([]));
            }
            assert_eq!(assess(db,"t",Purpose::Replay)?,Verdict::Blocked);
            Ok(())
        }).unwrap();
    }
}

#[test]
fn consultation_admission_survives_two_restarts_without_a_second_dispatch() {
    let project = Project::new();
    retired_commands(&project);
    let (event, admission) = project
        .open()
        .write(|db| {
            domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?;
            let event = automatic::owed(db, "t")?.unwrap().event;
            let ConsultationAdmission::Run(id) = automatic::admit_consultation_tx(db, "t", event)?
            else {
                panic!("missing consultation admission")
            };
            Ok((event, id))
        })
        .unwrap();
    for _ in 0..2 {
        project.open().write(|db| {
            assert!(matches!(automatic::admit_consultation_tx(db,"t",event)?,ConsultationAdmission::Interrupted(id) if id==admission));
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_STARTED'",[],|r|r.get::<_,i64>(0))?,1);
            Ok(())
        }).unwrap();
    }
}

const REASSIGN: &str = "Assign a different coordinator to recheck the missing export against the original delivery requirements and retain verified work.";

fn old_goal_refusal(project: &Project, attempts: i64) -> i64 {
    prior_commands(project).write(|db| {
        let gap = json!([{"id":"export","statement":"Deliver the complete export"}]);
        let prior = event_tx(db,"t","REVIEW_GOAL_NOT_MET",json!({
            "revision":1,"review":"_review_1","report_ref":"r_aaaaaaaaaa01","undelivered":gap,"no_progress":null
        }))?;
        let plan=json!({"outcomes":gap,"verification":[["cargo","test"]],
            "tasks":[{"id":"work","delivers":["export"]}]});
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=2,review_cycle=1,plan_json=? WHERE task_id='t'",[plan.to_string()])?;
        event_tx(db,"t","PLAN_ACCEPTED",json!({"revision":2,"plan":plan}))?;
        let review=json!({"verdict":"APPROVE","report_ref":"r_aaaaaaaaaa02",
            "goal_coverage":[{"id":"export","delivered":false}]});
        db.execute("INSERT INTO runtime_nodes VALUES ('t',2,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed','review2',?)",
            [review.to_string()])?;
        event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"review2","attempt_id":"review-x","result":review}))?;
        cortex_core::lifecycle::review::advance_tx(db,"t")?;
        let stop = automatic::owed(db,"t")?.expect("technical consultation");
        assert_eq!(stop.evidence["technical_stop"]["original_state"],"REVIEWING");
        assert_eq!(stop.evidence["strategy_change_required"]["prior_event"],prior);
        assert_eq!(stop.evidence["undelivered"],gap);

        // Recreate the previous runtime's refusal through normal authenticated
        // consultation. Withhold the retired assignment link until the upgrade.
        db.execute("UPDATE trusted_channels SET assignment_id='unbound' WHERE channel_id='old'",[])?;
        for attempt in 1..=attempts {
            if attempt>1 {
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                    WHERE type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED' AND task_id='t'",[])?;
            }
            support::legacy_coordinator_selects_strategy(db,"t","reassign",REASSIGN)?;
        }
        let refused:String=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t'
            AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED' ORDER BY id DESC LIMIT 1",[],|row|row.get(0))?;
        let receipt:Value=serde_json::from_str(&refused)?;
        assert_eq!(receipt["reason"],"consultation_effects_uncertain");
        assert_eq!(receipt["uncertainty"].as_array().unwrap().len(),HISTORY);
        assert!(!automatic::recover_targeted_decision_tx(db,"t")?);
        db.execute("UPDATE trusted_channels SET assignment_id='old' WHERE channel_id='old'",[])?;
        Ok(stop.event)
    }).unwrap()
}

#[test]
fn goal_reassignment_recovers_once_after_a_pending_or_exhausted_consultation() {
    use cortex_core::TaskState;
    for attempts in [1, automatic::CONSULTATION_ATTEMPT_LIMIT] {
        let project = Project::new();
        let event = old_goal_refusal(&project, attempts);
        let selected = project
            .open()
            .write(|db| {
                let state = if attempts == 1 {
                    TaskState::Recovering
                } else {
                    TaskState::Paused
                };
                assert_eq!(domain::task_tx(db, "t")?, (state, 2));
                assert!(automatic::recover_targeted_decision_tx(db, "t")?);
                let decision = automatic::owed(db, "t")?.unwrap();
                assert_eq!(decision.evidence["strategy"], "reassign");
                // The old decision still authorizes reassignment of the work.
                // Its free-text guidance does not authorize switching coordinators.
                assert_eq!(decision.evidence["switch_coordinator"], false);
                assert_eq!(decision.evidence["consultation_guidance"], REASSIGN);
                assert_eq!(decision.evidence["consultation_event"], event);
                assert!(decision.evidence["uncertainty"].is_null());
                Ok(decision.event)
            })
            .unwrap();
        project
            .open()
            .write(|db| {
                assert!(!automatic::recover_targeted_decision_tx(db, "t")?);
                assert_eq!(automatic::owed(db, "t")?.unwrap().event, selected);
                let resumed = automatic::resume_tx(db, "t", selected)?.expect("reassignment");
                assert_eq!(resumed["switch_coordinator"], false);
                assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 2));
                assert!(automatic::resume_tx(db, "t", selected)?.is_none());
                assert_eq!(assess(db, "t", Purpose::Replay)?, Verdict::Blocked);
                for (kind, count) in [
                    ("AUTOMATIC_TECHNICAL_CONSULTATION_STARTED", attempts),
                    ("TECHNICAL_RECOVERY_DECISION", attempts),
                    ("COORDINATOR_RECOVERY_STRATEGY_SELECTED", 1),
                    ("AUTOMATIC_RESUMED", 1),
                    ("OWNER_TASK_RESUMED", 0),
                ] {
                    assert_eq!(
                        db.query_row(
                            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                            [kind],
                            |row| row.get::<_, i64>(0)
                        )?,
                        count,
                        "{kind}"
                    );
                }
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn goal_reassignment_respects_owner_input_and_rejects_changed_delivery_evidence() {
    let project = Project::new();
    old_goal_refusal(&project, automatic::CONSULTATION_ATTEMPT_LIMIT);
    project.open().write(|db| {
        let before=domain::task_tx(db,"t")?;
        assert_eq!(before.0,cortex_core::TaskState::Paused);
        for change in [
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.initiator','owner')
                WHERE type='OWNER_TASK_PAUSED'",
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.undelivered[0].id','changed')
                WHERE type='REVIEW_GOAL_NOT_MET' AND json_extract(payload_json,'$.revision')=2",
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.no_progress.since',99)
                WHERE type='REVIEW_GOAL_NOT_MET' AND json_extract(payload_json,'$.revision')=2",
            "UPDATE runtime_nodes SET result_json=json_set(result_json,'$.goal_coverage[0].delivered',json('true'))
                WHERE node_id='_review_1' AND revision=2",
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.strategy','consult')
                WHERE type='TECHNICAL_RECOVERY_DECISION'",
            "INSERT INTO runtime_requests VALUES ('t','key-0','new','command_run','-','{\"settled\":true,\"complete\":false}')",
        ] {
            db.execute_batch("SAVEPOINT changed")?;
            assert!(db.execute(change,[])?>0);
            let events:i64=db.query_row("SELECT count(*) FROM runtime_events",[],|row|row.get(0))?;
            assert!(!automatic::recover_targeted_decision_tx(db,"t")?,"{change}");
            assert_eq!(domain::task_tx(db,"t")?,before);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events",[],|row|row.get::<_,i64>(0))?,events);
            db.execute_batch("ROLLBACK TO changed; RELEASE changed")?;
        }
        event_tx(db,"t","USER_STEERING",json!({"text":"Keep the task paused"}))?;
        Ok(())
    }).unwrap();
    project
        .open()
        .write(|db| {
            assert!(!automatic::recover_targeted_decision_tx(db, "t")?);
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
            Ok(())
        })
        .unwrap();
}

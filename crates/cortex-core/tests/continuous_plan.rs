//! Exercise plan continuity across fresh format-12 store handles. Only the worker
//! and the publication gateway are fixtures. Claims, reports and recovery use Core.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{
        completion::{add_review_tx, execution_baseline_tx, record_result_tx, EvidenceSnapshot},
        domain, plan, request_tx, worker_checks, FoundationGuards, TaskMachine,
    },
    ownership::{self, OwnerEpoch},
    recovery_context,
    scheduler::{self, SchedulingPolicy},
    store::documents::{Publication, Publisher},
    CoreResult, Store, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::{with_goal, Project};

struct Host;
impl SchedulingPolicy for Host {
    fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }
}

fn baseline() -> EvidenceSnapshot {
    EvidenceSnapshot {
        project_digest: Some("a".repeat(64)),
        head: Some("head".into()),
        ignored_digest: Some("1".repeat(64)),
        ..Default::default()
    }
}

fn step(id: &str, dependencies: &[&str]) -> Value {
    json!({"id":id,"objective":format!("Implement {id}"),"role":"general",
           "scope":[format!("src/{id}.rs")],"dependencies":dependencies})
}

fn begin(store: &Store) -> CoreResult<OwnerEpoch> {
    let machine = TaskMachine::new(store);
    let owner = machine.create("t", "Implement the feature", "owner")?;
    machine.transition(
        "t",
        &owner,
        "start",
        TaskState::Planning,
        None,
        &FoundationGuards,
    )?;
    Ok(owner)
}

fn start(store: &Store, initial: &Value) -> CoreResult<OwnerEpoch> {
    let owner = begin(store)?;
    store.write(|db| {
        plan::accept_tx(db, "t", "coordinator", "initial", initial)?;
        execution_baseline_tx(db, "t", &baseline())
    })?;
    Ok(owner)
}

#[test]
fn completed_work_keeps_its_original_diagnosis_across_three_revisions() -> CoreResult<()> {
    use cortex_core::lifecycle::{diagnosis, event_tx};

    let project = Project::new();
    let store = project.open();
    let mut owner = begin(&store)?;
    let initial = with_goal(&json!({"tasks":[step("base",&[])],"verification":[["cargo","test"]]}));
    store.write(|db| {
        plan::accept_tx(db, "t", "coordinator", "initial", &initial)?;
        // Recreate the plan shape persisted by older versions, where the base
        // node depended on a runtime-added diagnosis.
        let legacy = json!({"id":diagnosis::NODE,"role":"worker-debugger",
            "read_only":true,"scope":["."],"dependencies":[],"objective":"Diagnose build failure"});
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-debugger','Diagnose build failure',
             '[]','[\".\"]','execution','pending',NULL,NULL)",
            [diagnosis::NODE],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET dependencies_json=json_array(?) WHERE task_id='t' AND node_id='base'",
            [diagnosis::NODE],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET plan_json=json_insert(
                json_set(plan_json,'$.tasks[0].dependencies',json_array(?)),
                '$.tasks[#]',json(?)) WHERE task_id='t'",
            (diagnosis::NODE, legacy.to_string()),
        )?;
        execution_baseline_tx(db, "t", &baseline())
    })?;
    let gate = claim(&store, &owner, diagnosis::NODE)?;
    finish(&store, &owner, &gate, Outcome::Done)?;
    let base = claim(&store, &owner, "base")?;
    let report = finish(&store, &owner, &base, Outcome::Done)?;
    drop(store);

    for (revision, next) in [(2, "build"), (3, "check")] {
        let store = project.open();
        let remaining = with_goal(&json!({"tasks":[step(next,&["base"])],
            "verification":[["cargo","test"]]}));
        owner = store.write(|db| {
            let successor = ownership::acquire_tx(db, "t", next, Some(owner.epoch))?;
            domain::propose_replan_tx(
                db,
                "t",
                "coordinator",
                &format!("request-{next}"),
                "replan_request",
                &json!({"reason":format!("Add {next} after the module")}),
            )?;
            domain::settle_recovery_tx(db, "t", TaskState::Planning)?;
            let receipt = plan::accept_tx(db, "t", "coordinator", next, &remaining)?;
            assert_eq!(receipt["revision"], revision);
            let expected = if revision == 2 {
                json!(["base"])
            } else {
                json!(["base", "build"])
            };
            assert_eq!(receipt["retained_execution"], expected);
            let source: String = db.query_row(
                "SELECT json_extract(plan_json,'$._retained_execution.base.assignment')
                 FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(source, base);
            execution_baseline_tx(db, "t", &baseline())?;
            Ok(successor)
        })?;
        assert_eq!(current(&store, "base")?["report_ref"], report);
        assert_eq!(current(&store, "base")?["dependencies"], json!([]));
        let assignment = claim(&store, &owner, next)?;
        if revision == 2 {
            finish(&store, &owner, &assignment, Outcome::Done)?;
        } else {
            assert_ne!(assignment, base);
            store.write(|db| {
                let event: i64 = db.query_row(
                    "SELECT id FROM runtime_events WHERE task_id='t' AND type='WORKER_COMPLETED'
                     AND json_extract(payload_json,'$.assignment_ref')=?",
                    [&gate],
                    |r| r.get(0),
                )?;
                event_tx(
                    db,
                    "t",
                    "OUTCOME_EVIDENCE_INVALIDATED",
                    json!({"execution_event":event}),
                )?;
                assert_eq!(
                    plan::validate_submission(db, "t", &remaining)
                        .unwrap_err()
                        .code(),
                    "unknown_dependency"
                );
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn claim(store: &Store, owner: &OwnerEpoch, expected: &str) -> CoreResult<String> {
    let claims = scheduler::claim_ready(store, "t", owner, "host", &Host)?;
    assert_eq!(claims.len(), 1, "expected only {expected}");
    assert_eq!(current(store, expected)?["assignment"], claims[0]);
    Ok(claims.into_iter().next().unwrap())
}

fn current(store: &Store, id: &str) -> CoreResult<Value> {
    let snapshot = store.read(|db| recovery_context::snapshot(db, "t"))?;
    let mut matching = snapshot["current_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["node"] == id);
    let node = matching
        .next()
        .unwrap_or_else(|| panic!("missing step {id}"));
    assert!(matching.next().is_none(), "duplicate step {id}");
    Ok(node.clone())
}

fn compiler_probe(
    db: &Transaction<'_>,
    assignment: &str,
    dispatch: impl FnOnce() -> CoreResult<Value>,
) -> CoreResult<Value> {
    request_tx(
        db,
        "t",
        assignment,
        "probe",
        "command_run",
        &json!({"argv":["compiler","--version"]}),
        dispatch,
    )
}

enum Outcome {
    Done,
    CheckOutstanding,
    Failed,
}

fn finish(
    store: &Store,
    owner: &OwnerEpoch,
    assignment: &str,
    outcome: Outcome,
) -> CoreResult<String> {
    let worker = store.write(|db| {
        let worker = channels::issue_tx(db, "t", owner, Principal::Worker { assignment })?;
        channels::bind_session_tx(db, &worker, assignment)?;
        Ok(worker)
    })?;
    let channel = &worker.channel_id;
    let summary = if matches!(outcome, Outcome::Failed) {
        store.write(|db| {
            channels::authenticate(db, channel, worker.secret(), true)?;
            compiler_probe(db, assignment, || {
                Ok(json!({"tool_call_ref":"probe","settled":true,"complete":true,"exit_code":127}))
            })
        })?;
        "Compiler unavailable"
    } else {
        "Implemented the requested module"
    };
    let publisher = Publisher::new(store);
    let draft = publisher.create_draft("t", channel, "implementation", "draft")?;
    publisher.write_draft(
        "t",
        channel,
        &draft.draft_id,
        &format!("Cortex draft ID: `{}`\n\n{summary}", draft.draft_id),
    )?;
    let report = publisher.publish(
        "t",
        channel,
        &draft.draft_id,
        "publish",
        Publication {
            title: "Execution report",
            summary,
            author: "worker",
            source_revision: 0,
            artifacts: json!([]),
        },
    )?;
    let mut evidence = baseline();
    evidence
        .artifacts
        .insert(report.report_id.clone(), report.sha256);
    let mut result = json!({"report_ref":report.report_id,"summary":summary,"checks":[],"objective_status":"complete"});
    if matches!(outcome, Outcome::Failed) {
        result["objective_status"] = json!("partial");
        result["assignment_outcome"] = json!("failed");
        result["blocker"] =
            json!({"kind":"tool_unavailable","capability":"Compiler","detail":summary});
        result["remaining"] = json!(["Complete the build with the installed compiler"]);
    } else if matches!(outcome, Outcome::CheckOutstanding) {
        let checks = worker_checks::evaluate(
            &[json!({"name":"Device test","outcome":"not_run","blocker":"No device connected"})],
            &[],
            evidence.project_digest.as_deref(),
        )?;
        result["checks"] = json!(checks);
    }
    store.write(|db| {
        // The gateway binds the published report to the authenticated assignment.
        let identity = channels::authenticate(db, channel, worker.secret(), true)?;
        assert_eq!(identity.assignment.as_deref(), Some(assignment));
        db.execute(
            "INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','worker_result',?,?,?,'runtime',?)",
            (assignment, format!("result:{assignment}"), result.to_string(), cortex_core::now()),
        )?;
        record_result_tx(db, "t", assignment, &result, &evidence)?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
            [channel],
        )?;
        Ok(())
    })?;
    Ok(report.report_id)
}

#[test]
fn return_from_review_keeps_the_report_and_its_disclosed_check_gap() -> CoreResult<()> {
    let project = Project::new();
    let store = project.open();
    let initial = with_goal(&json!({"tasks":[step("base",&[])],"verification":[["cargo","test"]]}));
    let owner = start(&store, &initial)?;
    let base = claim(&store, &owner, "base")?;
    let report = finish(&store, &owner, &base, Outcome::CheckOutstanding)?;
    let mut changed = baseline();
    changed.project_digest = Some("b".repeat(64));
    store.write(|db| {
        add_review_tx(db, "t", &changed)?;
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Reviewing);
        domain::propose_replan_tx(
            db,
            "t",
            "coordinator",
            "add-device-check",
            "replan_request",
            &json!({"reason":"Arrange a device check before the final review"}),
        )?;
        domain::settle_recovery_tx(db, "t", TaskState::Planning)
    })?;
    drop(store);
    let store = project.open();
    let follow_up = with_goal(&json!({"tasks":[step("base",&[]),step("device",&["base"])],
        "verification":[["cargo","test"]]}));
    store.write(|db| {
        let receipt = plan::accept_tx(db, "t", "coordinator", "device-check", &follow_up)?;
        assert_eq!(receipt["retained_execution"], json!(["base"]));
        execution_baseline_tx(db, "t", &changed)
    })?;
    let kept = current(&store, "base")?;
    assert_eq!(kept["report_ref"], report);
    let check = &kept["result"]["checks"][0];
    assert_eq!(check["outcome"], "not_run");
    assert_eq!(check["evidence_strength"], "none");
    assert_eq!(check["blocker"], "No device connected");
    claim(&store, &owner, "device")?;
    Ok(())
}

#[test]
fn amendment_survives_restart_and_only_changes_unclaimed_work() -> CoreResult<()> {
    let project = Project::new();
    let store = project.open();
    let initial = with_goal(&json!({"tasks":[step("base",&[]),step("build",&["base"]),
        step("check",&["build"]),step("obsolete",&["build"])],"verification":[["cargo","test"]]}));
    let owner = start(&store, &initial)?;
    let first = claim(&store, &owner, "base")?;
    let report = finish(&store, &owner, &first, Outcome::Done)?;
    let running = claim(&store, &owner, "build")?;
    let raw: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?)
    })?;
    let mut amendment = json!({"expected_plan":format!("{:x}",Sha256::digest(raw.as_bytes())),
        "source_request":"change-check","plan":plan::steerable_plan(&serde_json::from_str(&raw)?)?});
    for index in [0, 1] {
        let mut forbidden = amendment.clone();
        forbidden["plan"]["tasks"][index]["objective"] = json!("Rewrite the module");
        let err = store
            .write(|db| plan::amend_active_tx(db, "t", &forbidden))
            .unwrap_err();
        assert_eq!(err.code(), "active_plan_node_already_claimed");
    }
    amendment["plan"]["tasks"].as_array_mut().unwrap().pop();
    amendment["plan"]["tasks"][2]["objective"] = json!("Check the new build");
    let receipt = store.write(|db| plan::amend_active_tx(db, "t", &amendment))?;
    assert_eq!(
        receipt["nodes"],
        json!({"added":[],"changed":["check"],"cancelled":["obsolete"]})
    );
    drop(store);
    let store = project.open();
    assert_eq!(current(&store, "base")?["report_ref"], report);
    assert_eq!(current(&store, "build")?["assignment"], running);
    assert_eq!(
        current(&store, "check")?["objective"],
        "Check the new build"
    );
    assert_eq!(
        store
            .write(|db| plan::amend_active_tx(db, "t", &amendment))
            .unwrap_err()
            .code(),
        "active_plan_changed"
    );
    assert!(scheduler::claim_ready(&store, "t", &owner, "host", &Host)?.is_empty());
    finish(&store, &owner, &running, Outcome::Done)?;
    claim(&store, &owner, "check")?;
    let nodes = store.read(|db| recovery_context::snapshot(db, "t"))?;
    assert!(nodes["current_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["node"] != "obsolete"));
    Ok(())
}

#[test]
fn recovery_can_name_a_completed_dependency_without_resubmitting_or_replaying_it() -> CoreResult<()>
{
    let project = Project::new();
    let store = project.open();
    let initial = with_goal(
        &json!({"tasks":[step("base",&[]),step("build",&["base"])],"verification":[["cargo","test"]]}),
    );
    let owner = start(&store, &initial)?;
    let base = claim(&store, &owner, "base")?;
    let report = finish(&store, &owner, &base, Outcome::Done)?;
    let build = claim(&store, &owner, "build")?;
    let diagnostic = finish(&store, &owner, &build, Outcome::Failed)?;
    store.write(|db| {
        assert!(domain::return_to_coordinator_tx(db, "t", "worker_failed")?);
        domain::settle_recovery_tx(db, "t", TaskState::Planning)
    })?;
    drop(store);
    let store = project.open();
    assert_eq!(current(&store, "build")?["report_ref"], diagnostic);
    let successor =
        store.write(|db| ownership::acquire_tx(db, "t", "restarted-host", Some(owner.epoch)))?;
    let mut remaining =
        with_goal(&json!({"tasks":[step("build",&["base"])],"verification":[["cargo","test"]]}));
    remaining["tasks"][0]["objective"] = json!("Use the installed compiler to finish the build");
    let receipt =
        store.write(|db| plan::accept_tx(db, "t", "coordinator", "repair", &remaining))?;
    assert_eq!(receipt["retained_execution"], json!(["base"]));
    drop(store);
    let store = project.open();
    store.write(|db| {
        // Reconcile both prior request keys. Neither may install another plan.
        assert_eq!(
            plan::accept_tx(db, "t", "coordinator", "initial", &initial)?["revision"],
            1
        );
        assert_eq!(
            plan::accept_tx(db, "t", "coordinator", "repair", &remaining)?,
            receipt
        );
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::PlanReady, 2));
        let probe = compiler_probe(db, &build, || {
            panic!("old compiler command dispatched again")
        })?;
        assert_eq!(probe["exit_code"], 127);
        execution_baseline_tx(db, "t", &baseline())
    })?;
    let kept = current(&store, "base")?;
    assert_eq!(kept["status"], "completed");
    assert_eq!(kept["report_ref"], report);
    assert_eq!(current(&store, "build")?["dependencies"], json!(["base"]));
    assert_eq!(
        scheduler::claim_ready(&store, "t", &owner, "host", &Host)
            .unwrap_err()
            .code(),
        "stale_owner"
    );
    let fresh = claim(&store, &successor, "build")?;
    assert_ne!(fresh, build);
    assert!(scheduler::claim_ready(&store, "t", &successor, "host", &Host)?.is_empty());
    store.read(|db| {
        let prior: String = db.query_row(
            "SELECT result_json FROM runtime_nodes
             WHERE task_id='t' AND revision=1 AND node_id='build' AND assignment_ref=?",
            [&build],
            |r| r.get(0),
        )?;
        let previous: Value = serde_json::from_str(&prior)?;
        assert_eq!(previous["report_ref"], diagnostic);
        assert_eq!(previous["blocker"]["detail"], "Compiler unavailable");
        let accepted: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='PLAN_ACCEPTED'
             AND json_extract(payload_json,'$.revision')=2",
            [],
            |r| r.get(0),
        )?;
        let event: Value = serde_json::from_str(&accepted)?;
        let links = event["nodes"]["continued"].as_array().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["node"], "build");
        assert_eq!(links[0]["source_revision"], 1);
        assert_eq!(links[0]["source_status"], "failed");
        assert_eq!(links[0]["reason"], "assignment_changed");
        assert_eq!(links[0]["changed_fields"], json!(["objective"]));
        let dispatches: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='ASSIGNMENT_CREATED'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(dispatches, 3);
        Ok(())
    })
}

fn assert_retained_plan_reaches_review(
    store: &Store,
    db: &Transaction<'_>,
    owner: &OwnerEpoch,
    manifest: &std::collections::BTreeMap<String, String>,
) -> CoreResult<()> {
    use cortex_core::lifecycle::execution::{advance_tx, ExecutionStep, Observation};
    let advance = |state, observe_execution| {
        advance_tx(
            store,
            db,
            "t",
            owner,
            &Host,
            scheduler::retry::RetryWindow::default,
            Observation {
                state,
                revision: 2,
                checkout_wait: false,
                checkout_busy: false,
                defer_read_only: false,
                write_baseline: false,
                observe_execution,
                failed_through: 0,
                e: &baseline(),
                baseline_manifest: Some(manifest),
            },
        )
    };
    assert!(matches!(
        advance(TaskState::PlanReady, false)?,
        ExecutionStep::Continue
    ));
    assert!(matches!(
        advance(TaskState::Executing, false)?,
        ExecutionStep::ObserveExecutionManifest { revision: 2 }
    ));
    assert!(matches!(
        advance(TaskState::Executing, true)?,
        ExecutionStep::Claimed(context) if context.state == TaskState::Reviewing
    ));
    let (retained, reviewers, verification): (i64, i64, String) = db.query_row(
        "SELECT count(*) FILTER (WHERE stage='execution' AND status='completed' AND assignment_ref IS NULL),
                count(*) FILTER (WHERE stage='review' AND status='running' AND assignment_ref IS NOT NULL),
                (SELECT json_extract(plan_json,'$.verification') FROM runtime_tasks WHERE task_id='t')
         FROM runtime_nodes WHERE task_id='t' AND revision=2",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!((retained, reviewers), (3, 1));
    assert_eq!(
        serde_json::from_str::<Value>(&verification)?,
        json!([["cargo", "test"]])
    );
    assert_eq!(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type IN ('REVIEW_NOT_REQUIRED','VERIFICATION_PASSED')",
        [], |r| r.get::<_, i64>(0),
    )?, 0);
    Ok(())
}

#[test]
fn reopened_unchanged_plan_rechecks_only_changed_inputs_and_consumers() -> CoreResult<()> {
    use cortex_core::lifecycle::{event_tx, steering};
    use std::collections::BTreeMap;

    let project = Project::new();
    let store = project.open();
    let mut work = step("work", &[]);
    work["scope"] = json!(["work.txt", "vendor/lib/src/foo.rs"]);
    let initial = with_goal(
        &json!({"tasks":[work,step("guide",&[]),step("check",&["work"])],
        "verification":[["cargo","test"]]}),
    );
    let owner = start(&store, &initial)?;
    let first = scheduler::claim_ready(&store, "t", &owner, "host", &Host)?;
    assert_eq!(first.len(), 2);
    let work = current(&store, "work")?["assignment"]
        .as_str()
        .unwrap()
        .to_owned();
    for assignment in first {
        finish(&store, &owner, &assignment, Outcome::Done)?;
    }
    let check = claim(&store, &owner, "check")?;
    finish(&store, &owner, &check, Outcome::Done)?;
    let guide_report = current(&store, "guide")?["report_ref"].clone();
    let mut manifest = BTreeMap::from([
        ("work.txt".to_owned(), "a".repeat(64)),
        ("vendor/lib".to_owned(), "d".repeat(64)),
        ("src/guide.rs".to_owned(), "b".repeat(64)),
    ]);
    store.write(|db| {
        plan::record_execution_inputs_tx(db,"t",Some(&manifest))?;
        // Seed the terminal boundary. The native session journey exercises
        // real synthesis, verification and checkout observations.
        db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'", [])?;
        assert!(domain::reopen_tx(db,"t")?);
        domain::settle_recovery_tx(db, "t", TaskState::Planning)?;
        event_tx(db, "t", "USER_STEERING",
            json!({"request":"follow-up","text":"Recheck the file","delivery":"boundary"}))?;
        assert!(steering::apply_pending_tx(db, "t")?);
        let reopen = plan::reopened_execution(db,"t")?.unwrap();
        let admit = |key:&str, proposal:&Value, observation:&plan::ReopenedManifest| {
            plan::accept_observed_tx(db,"t","coordinator",key,proposal,&json!([]),Some(observation))
        };
        let observed = plan::ReopenedManifest {event:reopen, files:Some(manifest.clone())};
        let incomplete = plan::ReopenedManifest {event:reopen, files:None};
        let refused = "reopened_execution_inputs_unavailable";
        assert_eq!(plan::validate_observed_submission(db,"t",&initial,Some(&incomplete)).unwrap_err().code(),refused);
        assert_eq!(admit("capped",&initial,&incomplete).unwrap_err().code(),refused);
        assert_eq!(plan::accept_tx(db,"t","coordinator","missing",&initial).unwrap_err().code(),refused);
        db.execute_batch("SAVEPOINT incomplete_prior")?;
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.inputs',NULL)
            WHERE task_id='t' AND type='EXECUTION_SCOPE_OBSERVED'",[])?;
        assert_eq!(admit("no_prior",&initial,&observed).unwrap_err().code(),refused);
        db.execute("DELETE FROM runtime_events WHERE task_id='t' AND type='EXECUTION_SCOPE_OBSERVED'",[])?;
        assert_eq!(admit("legacy",&initial,&observed).unwrap_err().code(),refused);
        let fresh = with_goal(&json!({"tasks":[step("new",&[])],"verification":[["cargo","test"]]}));
        let next = admit("fresh",&fresh,&incomplete)?;
        assert!(next["retained_execution"].is_null());
        db.execute_batch("ROLLBACK TO incomplete_prior; RELEASE incomplete_prior")?;
        db.execute_batch("SAVEPOINT no_change")?;
        // Simulate a prior attempt that halted before admission, then the
        // original bytes returned. Its old delta cannot decide this submission.
        event_tx(db,"t","REOPENED_EXECUTION_INPUTS_CHANGED",
            json!({"revision":1,"reopen_event":reopen,"changes":{"work":{}}}))?;
        let same = admit("same",&initial,&observed)?;
        assert_eq!(same["retained_execution"],json!(["check","guide","work"]));
        assert_retained_plan_reaches_review(&store, db, &owner, &manifest)?;
        db.execute_batch("ROLLBACK TO no_change; RELEASE no_change")?;
        db.execute_batch("SAVEPOINT newer_reopen")?;
        event_tx(db,"t","TASK_REOPENED",json!({"revision":1,"previous":"COMPLETED"}))?;
        assert_eq!(admit("stale",&initial,&observed).unwrap_err().code(),"active_plan_changed");
        db.execute_batch("ROLLBACK TO newer_reopen; RELEASE newer_reopen")?;
        db.execute_batch("SAVEPOINT nested")?;
        let mut nested = manifest.clone();
        nested.insert("vendor/lib".into(), "e".repeat(64));
        let nested = plan::ReopenedManifest {event:reopen,files:Some(nested)};
        assert_eq!(admit("nested",&initial,&nested)?["retained_execution"],json!(["guide"]));
        db.execute_batch("ROLLBACK TO nested; RELEASE nested")?;
        manifest.insert("work.txt".into(), "c".repeat(64));
        let now = plan::ReopenedManifest {event:reopen,files:Some(manifest)};
        let dependent = with_goal(&json!({"tasks":[step("next",&["work"])],"verification":[["cargo","test"]]}));
        assert_eq!(plan::validate_observed_submission(db,"t",&dependent,Some(&now)).unwrap_err().code(),"unknown_dependency");
        assert!(plan::validate_observed_submission(db,"t",&dependent,Some(&observed)).is_ok());
        let changed = admit("changed",&initial,&now)?;
        assert_eq!(changed["retained_execution"],json!(["guide"]));
        let reason:String = db.query_row("SELECT json_extract(payload_json,'$.nodes.continued[0].reason')
            FROM runtime_events WHERE task_id='t' AND type='PLAN_ACCEPTED' ORDER BY id DESC LIMIT 1",[],|row|row.get(0))?;
        assert_eq!(reason,"execution_inputs_changed");
        execution_baseline_tx(db,"t",&baseline())
    })?;
    assert_eq!(current(&store, "guide")?["report_ref"], guide_report);
    assert_eq!(current(&store, "check")?["status"], "pending");
    assert_ne!(claim(&store, &owner, "work")?, work);
    Ok(())
}

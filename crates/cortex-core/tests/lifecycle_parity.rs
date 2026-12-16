//! Selected behavioral ports of the named Python tests. Fixtures use real
//! format-12 SQLite/outbox transactions with fake engine/effect observations;
//! they are not production execution or installed-client qualification.
mod support;
use cortex_core::{
    lifecycle::{completion::*, domain::*, runtime::*, waits::*, *},
    ownership::{self, OwnerEpoch},
    ports::{CommandObservation, ProcessObservation},
    store::executor::StoreExecutor,
    CoreResult, Store, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;
fn evidence(c: char) -> EvidenceSnapshot {
    EvidenceSnapshot {
        project_digest: Some(c.to_string().repeat(64)),
        head: Some("head".into()),
        ignored_digest: Some("1".repeat(64)),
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

#[test]
fn deep_plan_risk_does_not_request_a_consultant() {
    let project = Project::new();
    let store = project.open();
    for (task, count, complexity, scope) in [
        ("sensitive", 1, "normal", "src/storage/migration.rs"),
        ("high", 1, "high", "src/button.rs"),
        ("large", 6, "normal", "src/button.rs"),
    ] {
        let nodes: Vec<_> = (0..count)
            .map(|i| {
                json!({
                    "id":format!("work{i}"),"role":"backend-dev","objective":"Proceed",
                    "complexity":complexity,"dependencies":[],"scope":[format!("{scope}.{i}")]
                })
            })
            .collect();
        let plan = support::with_goal(&json!({"tasks":nodes,"verification":[["cargo","test"]]}));
        TaskMachine::new(&store)
            .create(task, "Update project", "owner")
            .unwrap();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                    [task],
                )?;
                plan::accept_routed_tx(db, task, "coordinator", "plan", &plan, &json!([]))?;
                let event: Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED'",
                [task], |r| r.get::<_, String>(0),
            )?)?;
                assert_eq!(event["strategy"]["mode"], "deep");
                assert!(event["strategy"]["consultation"].is_null());
                let nodes = event["plan"]["tasks"].as_array().unwrap();
                assert_eq!(nodes.len(), count);
                assert!(nodes.iter().all(|node| node["id"] != "_consultation"));
                Ok(())
            })
            .unwrap();
    }
}

fn setup() -> (Project, Store, OwnerEpoch) {
    setup_with_baseline(&evidence('a'))
}
fn setup_with_baseline(baseline: &EvidenceSnapshot) -> (Project, Store, OwnerEpoch) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"verification":[["true"]]}).to_string()])?;
        execution_baseline_tx(db,"t",baseline)?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        bind(db,"n","a","xa","c")?;
        Ok(())
    }).unwrap();
    (p, s, o)
}

#[test]
fn review_finding_scope_requires_a_real_node_and_accepts_a_corrected_reference() {
    let (_p, s, _) = setup();
    s.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','running','review',NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',0,'_fix_1_n','worker-general','Repair','[]','[\"old\"]','execution','completed',NULL,NULL)", [])?;
        for node in ["force_cancel_runs", "clone", "unlisted-history"] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',0,?,'worker-general','Previous branch','[]','[\"src\"]','execution','completed',NULL,NULL)", [node])?;
        }
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'docs','worker-general','Documentation','[]','[\"docs\",\"src/shared\"]','execution','completed',NULL,NULL)", [])?;
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"review","packet":{"changed_files":{"files":[
            {"path":"src/lib.rs","last_write":{"node":"force_cancel_runs","revision":0}},
            {"path":"src/clone.rs","by":["clone"]},
            {"path":"old/lib.rs","last_write":{"node":"_fix_1_n","revision":0}}
        ]}}}))?;
        Ok(())
    }).unwrap();
    s.read(|db| {
        let empty =
            cortex_core::lifecycle::review::finding_scope_errors(db, "t", "review", &[], true)?;
        assert!(!empty.sprint_findings_required);
        let invalid = cortex_core::lifecycle::review::finding_scope_errors(
            db,
            "t",
            "review",
            &[json!({"node":"_fix_9_n","files":["src/lib.rs"],"fix":"repair"})],
            true,
        )?;
        assert_eq!(invalid.references.len(), 1);
        assert!(invalid.references[0].contains("unknown node"));
        let valid = cortex_core::lifecycle::review::finding_scope_errors(
            db,
            "t",
            "review",
            &[json!({"node":"_fix_1_n","files":["src/lib.rs"],"fix":"repair"})],
            true,
        )?;
        assert!(valid.references.is_empty() && valid.files.is_empty());
        let outside = cortex_core::lifecycle::review::finding_scope_errors(
            db,
            "t",
            "review",
            &[json!({"node":"_fix_1_n","files":["old/lib.rs"],"fix":"repair"})],
            true,
        )?;
        assert!(outside.references.is_empty());
        assert_eq!(outside.files.len(), 1);
        for (path, expected) in [
            ("src/lib.rs", 0),
            ("outside.txt", 1),
            ("src/shared/lib.rs", 1),
        ] {
            let result = cortex_core::lifecycle::review::finding_scope_errors(
                db,
                "t",
                "review",
                &[json!({"node":"force_cancel_runs","files":[path],"fix":"repair"})],
                true,
            )?;
            assert!(result.references.is_empty());
            assert_eq!(result.files.len(), expected, "{path}");
        }
        let clone = cortex_core::lifecycle::review::finding_scope_errors(
            db,
            "t",
            "review",
            &[json!({"node":"clone","files":["src/clone.rs"],"fix":"repair"})],
            true,
        )?;
        assert!(clone.references.is_empty() && clone.files.is_empty());
        let unlisted = cortex_core::lifecycle::review::finding_scope_errors(
            db,
            "t",
            "review",
            &[json!({"node":"unlisted-history","files":["src/lib.rs"],"fix":"repair"})],
            true,
        )?;
        assert_eq!(unlisted.references.len(), 1);
        Ok(())
    })
    .unwrap();
}
fn bind(db: &Transaction<'_>, node: &str, a: &str, attempt: &str, channel: &str) -> CoreResult<()> {
    db.execute(
        "UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE task_id='t' AND node_id=?
        AND revision=(SELECT revision FROM runtime_tasks WHERE task_id='t')",
        (a, node),
    )?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-backend-dev','ready','ready',?,?,1,'now','now')",
        (a,attempt,channel,format!("es-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,1,'now')",(channel,attempt))?;
    Ok(())
}
fn settle_fixture_attempt(db: &Transaction<'_>, attempt: &str, channel: &str) -> CoreResult<()> {
    cortex_core::channels::revoke_tx(db, channel)?;
    assert_eq!(
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE task_id='t' AND attempt_id=? AND channel_id=?",
            (attempt, channel),
        )?,
        1
    );
    Ok(())
}
fn publish(db: &Transaction<'_>, a: &str, report: &str) -> CoreResult<()> {
    db.execute(
        "INSERT INTO reports VALUES (?,'t','report',?,'now')",
        (report, format!("{report}.md")),
    )?;
    db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
        VALUES ('t','worker_result',?,?,?,'runtime','now')",(a,format!("result:{a}"),json!({"report_ref":report}).to_string()))?;
    Ok(())
}

fn published_assignment_report(
    store: &Store,
    channel: &str,
    template: &str,
    title: &str,
    summary: &str,
    body: &str,
) -> cortex_core::store::documents::Published {
    use cortex_core::store::documents::{Publication, Publisher};

    let publisher = Publisher::new(store);
    let draft = publisher
        .create_draft("t", channel, template, "draft")
        .unwrap();
    publisher
        .write_draft(
            "t",
            channel,
            &draft.draft_id,
            &format!("Cortex draft ID: `{}`\n\n{body}", draft.draft_id),
        )
        .unwrap();
    publisher
        .publish(
            "t",
            channel,
            &draft.draft_id,
            "publish",
            Publication {
                title,
                summary,
                author: "worker",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap()
}

fn record_execution(store: &Store, node: &str, failed: bool) {
    record_execution_attempt(store, node, node, failed);
}

fn record_execution_attempt(store: &Store, node: &str, name: &str, failed: bool) {
    let assignment = format!("assignment-{name}");
    let channel = format!("channel-{name}");
    let attempt = format!("attempt-{name}");
    store
        .write(|db| bind(db, node, &assignment, &attempt, &channel))
        .unwrap();
    let report = published_assignment_report(
        store,
        &channel,
        "implementation",
        "Execution report",
        "Observed execution",
        &format!("Report for {node}"),
    );
    let mut observed = EvidenceSnapshot::default();
    observed
        .artifacts
        .insert(report.report_id.clone(), report.sha256.clone());
    let mut result = json!({"report_ref":report.report_id,"summary":"Observed execution",
        "objective_status":"complete","checks":[]});
    if failed {
        result["objective_status"] = json!("partial");
        result["assignment_outcome"] = json!("failed");
        result["blocker"] = json!({"kind":"tool_unavailable","capability":"Fixture operation",
            "detail":"The final fixture operation was unavailable."});
        result["remaining"] = json!(["Repair the final part"]);
    }
    store.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','worker_result',?,?,?,'runtime','now')",
            (&assignment,format!("report:{name}"),json!({"report_ref":report.report_id}).to_string()))?;
        record_result_tx(db, "t", &assignment, &result, &observed)
    }).unwrap();
}

fn failed_worker_replan() -> (Project, Store, Value) {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Repair one step", "owner")
        .unwrap();
    let mut tasks: Vec<_> = (0..13)
        .map(|index| {
            json!({
                "id":format!("independent_{index}"),"role":"general",
                "objective":"Implement this part",
                "scope":[format!("src/part-{index}.rs")],"dependencies":[]
            })
        })
        .collect();
    tasks[12]["dependencies"] = json!(["independent_11"]);
    tasks[12]["role"] = json!("backend-dev");
    tasks.push(
        json!({"id":"blocked","role":"general","objective":"Implement the final part",
        "scope":["src/final.rs"],"dependencies":["independent_12"]}),
    );
    let initial = with_goal(&json!({"tasks":tasks,"verification":[["cargo","test"]]}));
    let mut replacement = initial.clone();
    replacement["tasks"][13]["id"] = json!("repair");
    replacement["tasks"][13]["objective"] =
        json!("Repair the final part using the retained diagnostic");
    let baseline = evidence('a');
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            plan::accept_tx(db, "t", "coordinator", "prior-plan", &initial)?;
            execution_baseline_tx(db, "t", &baseline)?;
            Ok(())
        })
        .unwrap();

    for index in 0..13 {
        record_execution(&store, &format!("independent_{index}"), false);
    }
    record_execution(&store, "blocked", true);
    store
        .write(|db| {
            assert!(return_to_coordinator_tx(db, "t", "worker_failed")?);
            settle_recovery_tx(db, "t", TaskState::Planning)?;
            Ok(())
        })
        .unwrap();
    (project, store, replacement)
}

#[test]
fn repeated_worker_blocker_limits_replans_and_keeps_independent_execution() {
    let (_project, store, mut replacement) = failed_worker_replan();
    replacement["tasks"][13]["id"] = json!("blocked");
    let baseline = evidence('a');
    for attempt in 2..=3 {
        replacement["tasks"][13]["objective"] =
            json!(format!("Repair the final part, attempt {attempt}"));
        store
            .write(|db| {
                let reply = plan::accept_tx(
                    db,
                    "t",
                    "coordinator",
                    &format!("retry-{attempt}"),
                    &replacement,
                )?;
                assert_eq!(reply["retained_execution"].as_array().unwrap().len(), 13);
                execution_baseline_tx(db, "t", &baseline)
            })
            .unwrap();
        record_execution_attempt(&store, "blocked", &format!("blocked-{attempt}"), true);
        store
            .write(|db| {
                assert!(return_to_coordinator_tx(db, "t", "worker_failed")?);
                settle_recovery_tx(db, "t", TaskState::Planning)
            })
            .unwrap();
    }

    let error = store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "same-failed-route", &replacement))
        .unwrap_err();
    let cortex_core::CoreError::WorkerRetryLimit(blocked) = error else {
        panic!("expected retry limit, got {error}");
    };
    assert_eq!(blocked["node"], "blocked");
    assert_eq!(blocked["limit"], 3);
    assert_eq!(blocked["blocker"]["capability"], "Fixture operation");
    assert_eq!(state(&store), "PLANNING");

    replacement["tasks"][13]["role"] = json!("retired-worker");
    let unavailable = store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "unavailable-role", &replacement))
        .unwrap_err();
    assert_eq!(unavailable.code(), "unknown_worker_role");

    replacement["tasks"][13]["role"] = json!("explorer");
    replacement["tasks"][13]["required_tools"] = json!(["project_edit"]);
    let read_only = store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "role-cannot-edit", &replacement))
        .unwrap_err();
    assert_eq!(read_only.code(), "worker_requires_write_access");
    assert_eq!(state(&store), "PLANNING");

    replacement["tasks"][13]["role"] = json!("backend-dev");
    store
        .write(|db| {
            let reply = plan::accept_tx(db, "t", "coordinator", "different-role", &replacement)?;
            assert_eq!(reply["retained_execution"].as_array().unwrap().len(), 13);
            let pending: (String, String) = db.query_row(
                "SELECT node_id,role FROM runtime_nodes JOIN runtime_tasks USING(task_id,revision)
             WHERE task_id='t' AND status='pending'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(pending, ("blocked".into(), "worker-backend-dev".into()));
            let reused: i64 = db.query_row(
                "SELECT count(*) FROM runtime_nodes current
             JOIN runtime_tasks t ON t.task_id=current.task_id AND t.revision=current.revision
             JOIN runtime_nodes original ON original.task_id=current.task_id
               AND original.node_id=current.node_id AND original.revision=1
             WHERE current.task_id='t' AND current.status='completed'
               AND current.assignment_ref IS NULL
               AND current.result_json=original.result_json",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(reused, 13);
            Ok(())
        })
        .unwrap();
}

#[test]
fn worker_failure_replan_invalidates_dynamic_and_transitive_consumers() {
    let (_project, store, mut replacement) = failed_worker_replan();
    store.write(|db| {
        let (event, report): (i64, String) = db.query_row(
            "SELECT id,json_extract(payload_json,'$.result.report_ref') FROM runtime_events
             WHERE task_id='t' AND type='WORKER_COMPLETED'
               AND json_extract(payload_json,'$.assignment_ref')='assignment-independent_0'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // 11 consumed 0 through a handoff, then 12 consumed 11 through the plan.
        change_tx(db, &mut json!({
            "task_id":"t","revision":1,"wait_id":"handoff","kind":"dependency",
            "node_id":"independent_11","assignment_ref":"assignment-independent_11",
            "status":"resumed","decision":"linked","producer":"independent_0",
            "producer_result":{"node":"independent_0","assignment_ref":"assignment-independent_0",
                "event_id":event,"report_ref":report,"status":"completed"}
        }))?;
        db.execute_batch("SAVEPOINT unchanged_producer")?;
        let kept = plan::accept_tx(db, "t", "coordinator", "unchanged", &replacement)?;
        assert_eq!(kept["retained_execution"].as_array().unwrap().len(), 13);
        db.execute_batch("ROLLBACK TO unchanged_producer; RELEASE unchanged_producer")?;
        replacement["tasks"][0]["objective"] = json!("Produce a different input");
        let reply = plan::accept_tx(db, "t", "coordinator", "changed", &replacement)?;
        let kept = reply["retained_execution"].as_array().unwrap();
        assert_eq!(kept.len(), 10);
        for id in ["independent_0", "independent_11", "independent_12"] {
            assert!(!kept.contains(&json!(id)));
        }
        Ok(())
    }).unwrap();
}

#[test]
fn worker_failure_replan_required_read_binds_original_report_and_current_attempt() {
    use cortex_core::required_reports::{selected, unread};

    let (_project, store, mut replacement) = failed_worker_replan();
    replacement["tasks"][13]["required_reports"] = json!([{"from_node":"independent_12"}]);
    let original: (i64, String, String) = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT id,json_extract(payload_json,'$.result.report_ref'),
                    json_extract(payload_json,'$.result.report_digest') FROM runtime_events
             WHERE task_id='t' AND type='WORKER_COMPLETED'
               AND json_extract(payload_json,'$.assignment_ref')='assignment-independent_12'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    let page = cortex_core::store::documents::Publisher::new(&store)
        .read_report("t", &original.1, None, 1024)
        .unwrap();
    assert!(page.next_cursor.is_none());
    store.write(|db| {
        plan::accept_tx(db, "t", "coordinator", "required", &replacement)?;
        let entries = selected(db, "t", "repair")?;
        assert_eq!(entries, vec![json!({"from_node":"independent_12","available":true,
            "binding_event":original.0,"report_id":original.1,"sha256":original.2})]);
        bind(db, "repair", "repair-assignment", "repair-attempt", "repair-channel")?;
        let missing = |attempt| unread(db, "t", "repair-assignment", "repair-channel", attempt);
        assert_eq!(missing("repair-attempt")?, entries);
        event_tx(db, "t", "REPORT_PAGE_READ", json!({
            "assignment_ref":"repair-assignment","channel_id":"repair-channel","attempt":"repair-attempt",
            "report_id":original.1,"sha256":page.sha256,"required_inline":true,
            "start_character":0,"end_character":page.markdown.chars().count(),
            "total_characters":page.total_characters
        }))?;
        assert!(missing("repair-attempt")?.is_empty());
        assert_eq!(missing("other-attempt")?, entries);
        Ok(())
    }).unwrap();
}

#[test]
fn worker_failure_replan_keeps_thirteen_accepted_reports_for_fresh_review() {
    use sha2::{Digest, Sha256};

    let (project, store, replacement) = failed_worker_replan();
    let baseline = evidence('a');
    // Independent edits land between recovery revisions. Older reports remain
    // available, while their acceptance still needs a review of the current inputs.
    std::fs::write(project.0.join("other-work.txt"), "A separate edit").unwrap();
    let mut current = evidence('b');
    current.project_digest = Some(format!(
        "{:x}",
        Sha256::digest(std::fs::read(project.0.join("other-work.txt")).unwrap())
    ));
    store
        .write(|db| {
            db.execute_batch("SAVEPOINT changed_prerequisite")?;
            let mut changed = replacement.clone();
            changed["tasks"][11]["objective"] = json!("An updated prerequisite");
            let preview = plan::accept_tx(db, "t", "coordinator", "changed-plan", &changed)?;
            assert_eq!(preview["retained_execution"].as_array().unwrap().len(), 11);
            db.execute_batch("ROLLBACK TO changed_prerequisite; RELEASE changed_prerequisite")?;
            let reply = plan::accept_tx(db, "t", "coordinator", "recovery-plan", &replacement)?;
            assert_eq!(reply["retained_execution"].as_array().unwrap().len(), 13);
            let retained: i64 = db.query_row(
                "SELECT count(*) FROM runtime_nodes new JOIN runtime_nodes old
                ON old.task_id=new.task_id AND old.node_id=new.node_id AND old.revision=1
               WHERE new.task_id='t' AND new.revision=2 AND new.status='completed'
                AND new.result_json=old.result_json AND new.assignment_ref IS NULL
                AND old.assignment_ref IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(retained, 13);
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_nodes
            WHERE task_id='t' AND revision=2 AND status='pending' AND node_id='repair'",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                1
            );
            execution_baseline_tx(db, "t", &current)?;
            Ok(())
        })
        .unwrap();
    record_execution(&store, "repair", false);
    store
        .write(|db| {
            db.execute_batch("SAVEPOINT unchanged_checkout")?;
            add_review_tx(db, "t", &baseline)?;
            let state: String = db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id='t'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(
                state, "REVIEWING",
                "a baseline match may not waive the fresh review"
            );
            db.execute_batch("ROLLBACK TO unchanged_checkout; RELEASE unchanged_checkout")?;
            add_review_tx(db, "t", &current)?;
            let packet = cortex_core::lifecycle::reconciliation::review_packet_tx(
                db,
                "t",
                "_review_1",
                None,
                None,
                &Default::default(),
            )?;
            assert_eq!(packet["retained_execution"].as_array().unwrap().len(), 13);
            assert_eq!(packet["predecessor_reports"].as_array().unwrap().len(), 14);
            let approvals: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events
            WHERE task_id='t' AND type IN ('REVIEW_NOT_REQUIRED','VERIFICATION_PASSED')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(approvals, 0);
            Ok(())
        })
        .unwrap();
    assert_eq!(state(&store), "REVIEWING");
    assert_eq!(
        std::fs::read_to_string(project.0.join("other-work.txt")).unwrap(),
        "A separate edit"
    );
}

#[test]
fn completed_consultation_report_survives_a_plan_without_consultation() {
    use cortex_core::store::documents::{Publication, Publisher};

    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    let plan = support::with_goal(&json!({
        "tasks":[{"id":"work","role":"backend-dev","objective":"Update the file",
            "dependencies":[],"scope":["src"]}],"verification":[["cargo","test"]]
    }));
    let proposal = json!({"question":"Which approach should we choose?",
        "reason":"The project records do not distinguish the two approaches"});
    let baseline = evidence('a');
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            propose_replan_tx(
                db,
                "t",
                "coordinator",
                "first",
                "escalation_request",
                &proposal,
            )?;
            settle_recovery_tx(db, "t", TaskState::Planning)?;
            plan::accept_tx(db, "t", "coordinator", "first-plan", &plan)?;
            execution_baseline_tx(db, "t", &baseline)?;
            bind(
                db,
                "_consultation",
                "advice",
                "advice-attempt",
                "advice-channel",
            )?;
            Ok(())
        })
        .unwrap();

    let publisher = Publisher::new(&store);
    let draft = publisher
        .create_draft("t", "advice-channel", "general", "advice-draft")
        .unwrap();
    publisher
        .write_draft(
            "t",
            "advice-channel",
            &draft.draft_id,
            &format!(
                "Cortex draft ID: `{}`\n\nIndependent advice",
                draft.draft_id
            ),
        )
        .unwrap();
    let report = publisher
        .publish(
            "t",
            "advice-channel",
            &draft.draft_id,
            "advice-report",
            Publication {
                title: "Advice",
                summary: "Use the second approach",
                author: "worker",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    let mut observed = baseline;
    observed
        .artifacts
        .insert(report.report_id.clone(), report.sha256.clone());
    store.write(|db| {
        // This is the assignment publication marker retained by the result gateway.
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','worker_result','advice','advice-publication',?,'runtime','now')",
            [json!({"report_ref":report.report_id}).to_string()])?;
        record_result_tx(db, "t", "advice", &json!({"report_ref":report.report_id,"summary":"Advice","checks":[]}), &observed)?;
        propose_replan_tx(db, "t", "coordinator", "ordinary", "replan_request", &json!({"reason":"Use the advice"}))?;
        settle_recovery_tx(db, "t", TaskState::Planning)?;
        plan::accept_tx(db, "t", "coordinator", "second-plan", &plan)?;
        Ok(())
    }).unwrap();

    store
        .read(|db| {
            let snapshot = cortex_core::recovery_context::snapshot(db, "t")?;
            let extra = cortex_core::assignment_brief::extras(
                db,
                "t",
                "work",
                "worker-backend-dev",
                "execution",
            )?;
            for value in [snapshot, extra] {
                assert_eq!(
                    value["previous_consultation"]["report_id"],
                    report.report_id
                );
                assert_eq!(value["previous_consultation"]["sha256"], report.sha256);
                assert_eq!(value["previous_consultation"]["plan_revision"], 1);
            }
            Ok(())
        })
        .unwrap();

    let new_basis = json!({"question":proposal["question"],"reason":proposal["reason"],
        "report_ids":[report.report_id]});
    store
        .write(|db| {
            propose_replan_tx(
                db,
                "t",
                "coordinator",
                "new",
                "escalation_request",
                &new_basis,
            )?;
            settle_recovery_tx(db, "t", TaskState::Planning)?;
            plan::accept_tx(db, "t", "coordinator", "third-plan", &plan)?;
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t'
            AND type='CONSULTATION_REQUIRED' ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            let packet: Value = serde_json::from_str(&raw)?;
            assert_eq!(
                packet["dependency_reports"][0]["report_id"],
                report.report_id
            );
            assert_eq!(packet["dependency_reports"][0]["sha256"], report.sha256);
            Ok(())
        })
        .unwrap();
}
fn finish_execution(s: &Store, e: &mut EvidenceSnapshot) {
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| {
        publish(db, "a", "r")?;
        record_result_tx(
            db,
            "t",
            "a",
            &json!({"report_ref":"r","summary":"done","checks":[]}),
            e,
        )
    })
    .unwrap();
}
fn verified(s: &Store, o: &OwnerEpoch, e: &EvidenceSnapshot) {
    s.write(|db| {
        retain_check_tx(
            db,
            "t",
            o,
            "check",
            &["true".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(0),
                receipt_ref: "fake-executor:1".into(),
            },
            e,
        )?;
        assert!(record_verification_tx(db, "t", &["check".into()], e)?);
        db.execute(
            "UPDATE runtime_tasks SET synthesis='Done' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
}
// Mirrors tests/test_runtime_task_machine.py::test_planned_work_that_changed_nothing_completes_without_review.
#[test]
fn no_change_waiver_verification_then_runtime_completion() {
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "VERIFYING");
    verified(&s, &o, &e);
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "COMPLETED");
}

#[test]
fn coordinator_phase_plan_choice_applies_only_at_first_matching_clean_boundary() {
    use cortex_core::channels;
    for (read_only, next, expected) in [
        (true, "verification", TaskState::Verifying),
        (false, "review", TaskState::Reviewing),
        (false, "verification", TaskState::Planning),
        (true, "review", TaskState::Planning),
    ] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store)
            .create("t", "Update the project", "owner")
            .unwrap();
        let mut plan = with_goal(&json!({"tasks":[{"id":"n","role":"backend-dev",
            "objective":"Check implementation","scope":["src"],"dependencies":[]}],
            "verification":[["cargo","test"]]}));
        if read_only {
            plan["tasks"][0]["read_only"] = json!(true);
        }
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "main")?;
                let submit = |choice| {
                    plan::accept_submission_tx(
                        db,
                        "t",
                        &c.channel_id,
                        "plan",
                        &json!({"request_key":"plan","plan":plan,"next_phase":choice}),
                        &json!([]),
                        None,
                    )
                };
                assert_eq!(submit("other").unwrap_err().code(), "invalid_arguments");
                let reply = submit(next)?;
                assert_eq!(reply["next_phase"], next);
                assert_eq!(submit(next)?, reply);
                assert_eq!(
                    submit(if next == "review" {
                        "verification"
                    } else {
                        "review"
                    })
                    .unwrap_err()
                    .code(),
                    "payload_conflict"
                );
                channels::revoke_tx(db, &c.channel_id)?;
                execution_baseline_tx(db, "t", &evidence('a'))?;
                bind(db, "n", "a", "xa", "c")
            })
            .unwrap();
        let mut snapshot = evidence(if read_only { 'a' } else { 'b' });
        finish_execution(&store, &mut snapshot);
        drop(store);
        let store = project.open();
        store.write(|db| {
            for boundary in ["WORKER_FAILED", "OWNER_TASK_PAUSED", "PLAN_AMENDED", "STEERING_APPLIED"] {
                db.execute_batch("SAVEPOINT interrupted")?;
                event_tx(db, "t", boundary, json!({"revision":1}))?;
                add_review_tx(db, "t", &snapshot)?;
                assert!(pending_phase(db, "t")?.is_some(), "{boundary}");
                db.execute_batch("ROLLBACK TO interrupted; RELEASE interrupted")?;
            }
            add_review_tx(db, "t", &snapshot)?;
            assert_eq!(domain::task_tx(db, "t")?, (expected, 1));
            let count:i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t'
                AND type='COORDINATOR_PHASE_STARTED' AND json_extract(payload_json,'$.plan_event') IS NOT NULL",
                [], |row| row.get(0))?;
            assert_eq!(count, i64::from(expected != TaskState::Planning));
            if expected == TaskState::Verifying {
                verification_preflight_tx(db, "t", &snapshot)?;
            } else if expected == TaskState::Reviewing {
                bind(db, "_review_1", "ar", "xr", "cr")?;
                start_review_tx(db, "t", "ar", &snapshot)?;
                publish(db, "ar", "review")?;
                snapshot.artifacts.insert("review".into(), "e".repeat(64));
                record_result_tx(db, "t", "ar", &json!({"report_ref":"review","summary":"Approved","checks":[],
                    "verdict":"APPROVE","goal_coverage":[{"id":"goal","delivered":true}]}), &snapshot)?;
                review::advance_tx(db, "t")?;
                assert_eq!(pending_phase(db, "t")?.unwrap()["advance"], "verification");
            } else {
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "second")?;
                let phase = pending_phase(db, "t")?.unwrap();
                let advice = unchanged_submission_advance(db,"t",&c.channel_id,"choose",
                    &json!({"request_key":"choose","plan":plan,"next_phase":phase["advance"]}))?.unwrap();
                assert_eq!(advice["advance"], phase["advance"]);
                let start = |op, shown| start_phase_tx(db,"t",&c.channel_id,"choose",op,&json!({"request_key":"choose"}),shown);
                let operation = if read_only {"start_verification"} else {"start_review"};
                let other = if read_only {"start_review"} else {"start_verification"};
                let shown = phase["readiness_event"].as_i64();
                assert_eq!(start(operation,None).unwrap_err().code(), "stale_phase_decision");
                assert_eq!(start(operation,Some(0)).unwrap_err().code(), "stale_phase_decision");
                assert_eq!(start(other,shown).unwrap_err().code(), "stale_phase_decision");
                let result = start(operation, shown)?;
                assert_eq!(start(operation, None)?, result);
                assert_eq!(start(other,shown).unwrap_err().code(), "payload_conflict");
            }
            Ok(())
        }).unwrap();
    }
}

#[test]
fn coordinator_phase_decisions_survive_restart_and_require_the_bound_review() {
    coordinator_phase_decisions(false);
}

#[test]
fn read_only_waiver_still_needs_coordinator_verification_and_keeps_checks() {
    coordinator_phase_decisions(true);
}

fn coordinator_phase_decisions(read_only: bool) {
    use cortex_core::{channels, scheduler};
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Update the project", "owner")
        .unwrap();
    let issue = |db: &Transaction<'_>| -> CoreResult<String> {
        let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
        channels::bind_session_tx(db, &c, "main")?;
        assert_eq!(
            channels::authenticate(db, &c.channel_id, c.secret(), true)?.role,
            "coordinator"
        );
        Ok(c.channel_id)
    };
    let mut plan = with_goal(&json!({"tasks":[{"id":"n","role":"backend-dev",
        "objective":"Check implementation","scope":["src"],"dependencies":[]}],
        "verification":[["cargo","test"]]}));
    if read_only {
        plan["tasks"][0]["read_only"] = json!(true);
    }
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            let channel = issue(db)?;
            plan::accept_tx(db, "t", &channel, "plan", &plan)?;
            assert_eq!(reconciliation::investigation_only(db, "t")?, read_only);
            channels::revoke_tx(db, &channel)?;
            execution_baseline_tx(db, "t", &evidence('a'))?;
            bind(db, "n", "a", "xa", "c")
        })
        .unwrap();
    let mut snapshot = evidence(if read_only { 'a' } else { 'b' });
    finish_execution(&store, &mut snapshot);
    let first = if read_only { "verification" } else { "review" };
    store.write(|db| {
        // A pre-upgrade plan still has its original channel-bound receipt.
        db.execute_batch("SAVEPOINT old_plan")?;
        db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.coordinator_phases')
            WHERE type='PLAN_ACCEPTED' AND task_id='t'", [])?;
        add_review_tx(db, "t", &snapshot)?;
        assert_eq!(pending_phase(db, "t")?.unwrap()["advance"], first);
        db.execute_batch("ROLLBACK TO old_plan; RELEASE old_plan")?;
        add_review_tx(db, "t", &snapshot)
    }).unwrap();
    assert_eq!(state(&store), "PLANNING");
    for target in [
        TaskState::PlanReady,
        TaskState::Reviewing,
        TaskState::Verifying,
    ] {
        assert_eq!(
            TaskMachine::new(&store)
                .transition(
                    "t",
                    &owner,
                    "plain-transition",
                    target,
                    None,
                    &FoundationGuards,
                )
                .unwrap_err()
                .code(),
            "invalid_state_transition"
        );
    }
    let authorize = |db: &Transaction<'_>, expected: &str| -> CoreResult<()> {
        let phase = pending_phase(db, "t")?.unwrap();
        assert_eq!(phase["advance"], expected);
        let channel = issue(db)?;
        let args = json!({"request_key":"decide","advance":expected,"readiness_event":phase["readiness_event"]});
        let advise = |key, proposed| {
            cortex_core::lifecycle::completion::unchanged_plan_advance(
                db, "t", &channel, key, proposed,
            )
        };
        assert_eq!(advise("decide", &plan)?, Some(args.clone()));
        let mut changed = plan.clone();
        changed["tasks"][0]["objective"] = json!("Check a different input");
        assert_eq!(advise("decide", &changed)?, None);
        request_tx(db, "t", &channel, "occupied", "fixture", &json!({}), || {
            Ok(json!({}))
        })?;
        assert_eq!(advise("occupied", &plan)?, None);
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        let mut stale = args.clone();
        stale["readiness_event"] = json!(0);
        assert_eq!(
            advance_phase_tx(db, "t", &channel, "decide", &stale)
                .unwrap_err()
                .code(),
            "stale_phase_decision"
        );
        let mut wrong = args.clone();
        wrong["advance"] = json!(if expected == "review" {
            "verification"
        } else {
            "review"
        });
        assert_eq!(
            advance_phase_tx(db, "t", &channel, "decide", &wrong)
                .unwrap_err()
                .code(),
            "stale_phase_decision"
        );
        let reply = advance_phase_tx(db, "t", &channel, "decide", &args)?;
        assert_eq!(reply, advance_phase_tx(db, "t", &channel, "decide", &args)?);
        assert!(pending_phase(db, "t")?.is_none());
        channels::revoke_tx(db, &channel)
    };
    store.write(|db| authorize(db, first)).unwrap();
    drop(store);
    let store = project.open();
    let consume = |db: &Transaction<'_>, snapshot: &EvidenceSnapshot| -> CoreResult<()> {
        execution::advance_tx(
            &store,
            db,
            "t",
            &owner,
            &scheduler::policy::NativePolicy::default(),
            scheduler::retry::RetryWindow::default,
            execution::Observation {
                state: TaskState::PlanReady,
                revision: 1,
                checkout_wait: false,
                checkout_busy: false,
                defer_read_only: false,
                write_baseline: false,
                observe_execution: false,
                failed_through: 0,
                e: snapshot,
                baseline_manifest: None,
            },
        )?;
        Ok(())
    };
    let review_event = store
        .write(|db| {
            if read_only {
                return Ok(db.query_row(
                    "SELECT id FROM runtime_events WHERE task_id='t' AND type='REVIEW_NOT_REQUIRED'
                       AND json_extract(payload_json,'$.reason')='no_project_changes'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?);
            }
            consume(db, &snapshot)?;
            add_review_tx(db, "t", &snapshot)?;
            assert_eq!(domain::task_tx(db, "t")?, (TaskState::Reviewing, 1));
            bind(db, "_review_1", "ar", "xr", "cr")?;
            start_review_tx(db, "t", "ar", &snapshot)?;
            publish(db, "ar", "review")?;
            snapshot.artifacts.insert("review".into(), "e".repeat(64));
            record_result_tx(
                db,
                "t",
                "ar",
                &json!({"report_ref":"review","summary":"Approved","checks":[],
            "verdict":"APPROVE","goal_coverage":[{"id":"goal","delivered":true}]}),
                &snapshot,
            )?;
            review::advance_tx(db, "t")?;
            assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 1));
            let phase = pending_phase(db, "t")?.unwrap();
            let review_event: i64 = db.query_row(
                "SELECT id FROM runtime_events WHERE task_id='t' AND type='WORKER_COMPLETED'
                   AND json_extract(payload_json,'$.assignment_ref')='ar'
                   AND json_extract(payload_json,'$.result.verdict')='APPROVE'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(phase["review_event"], review_event);
            assert_eq!(
                verification_preflight_tx(db, "t", &snapshot)
                    .unwrap_err()
                    .code(),
                "verification_not_expected"
            );
            authorize(db, "verification")?;
            Ok(review_event)
        })
        .unwrap();
    store.write(|db| {
        consume(db, &snapshot)?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Verifying, 1));
        assert_eq!(verification_authority(db, "t")?.0, Some(review_event));
        verification_preflight_tx(db, "t", &snapshot)?;
        assert_eq!(verification_preflight_tx(db, "t", &evidence('c')).unwrap_err().code(),
            "verification_review_revision_changed");
        let count = |sql| db.query_row(sql, [], |row| row.get::<_, i64>(0));
        assert_eq!(count("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='EXECUTION_BASELINE'")?, 1);
        assert_eq!(count("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND stage='review'")?, i64::from(!read_only));
        assert_eq!(count("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='VERIFICATION_PASSED'")?, 0);
        let plan: String = db.query_row("SELECT plan_json FROM runtime_tasks WHERE task_id='t'", [], |row| row.get(0))?;
        assert_eq!(verification_commands(db, "t", &serde_json::from_str(&plan)?)?, vec![vec!["cargo", "test"]]);
        Ok(())
    }).unwrap();
}

// Mirrors tests/test_runtime_task_machine.py::test_a_model_cannot_skip_review_of_changed_work.
#[test]
fn changed_work_requires_independent_review_before_verification() {
    let (_p, s, o) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "REVIEWING");
    assert!(s
        .write(|db| retain_check_tx(
            db,
            "t",
            &o,
            "early",
            &["true".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(0),
                receipt_ref: "early".into()
            },
            &e
        ))
        .is_err());
    e.artifacts.insert("review".into(), "e".repeat(64));
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        record_result_tx(
            db,
            "t",
            "ar",
            &json!({"report_ref":"review","summary":"Approved","checks":[],"verdict":"APPROVE"}),
            &e,
        )?;
        // The controller selects VERIFYING only after the bound approval.
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    verified(&s, &o, &e);
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    e.workers
        .insert("xr".into(), ProcessObservation::ConfirmedExited);
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "COMPLETED");
}
#[test]
fn historical_command_completion_requires_fresh_review_and_verification() {
    let (_p, store, owner) = setup();
    let mut snapshot = evidence('b');
    let receipt = json!({"tool_call_ref":"old-command","settled":true,"complete":false,
        "failure":"outcome_not_recorded","settlement_evidence":"supervisor_and_process_group_gone",
        "outcome":"unknown"});
    store.write(|db| {
        event_tx(db,"t","ASSIGNMENT_CREATED",json!({"revision":1,"assignment_ref":"old"}))?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at,revoked_at)
            VALUES ('old','hash','t','thread','worker','old-x','old',1,'now','now')",[])?;
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
            VALUES ('old','t','old-x','worker-backend-dev','ready','terminated','old',1,'now','now')",[])?;
        db.execute("INSERT INTO capacity_reservations VALUES ('old','engine','t','old','old-x','worker','released','now','now','process_exited')",[])?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','key','old','outside_command','-',?)",[receipt.to_string()])?;
        assert_eq!(automatic::settle_unknown_effects_tx(db,"t")?.len(),1);
        db.execute("UPDATE runtime_tasks SET revision=2,plan_json=? WHERE task_id='t'",
            [json!({"verification":[["cargo","test"]]}).to_string()])?;
        db.execute("UPDATE runtime_nodes SET revision=2 WHERE task_id='t'",[])?;
        // The previous plan already had approval of these exact bytes.
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_2','worker-code-reviewer',
            'Prior review','[]','[\"**\"]','review','completed','prior-review',?)",
            [json!({"verdict":"APPROVE","project_digest":snapshot.project_digest,
                "ignored_digest":snapshot.ignored_digest}).to_string()])?;
        event_tx(db,"t","PLAN_ACCEPTED",json!({"revision":2}))?;
        Ok(())
    }).unwrap();
    finish_execution(&store, &mut snapshot);
    snapshot.artifacts.insert("review".into(), "e".repeat(64));
    for attempt in ["old-x", "xa", "xr"] {
        snapshot
            .workers
            .insert(attempt.into(), ProcessObservation::ConfirmedExited);
    }
    store.write(|db| {
        // A recorded uncertainty alone is insufficient to disallow the waiver.
        db.execute_batch("SAVEPOINT without_historical_receipt")?;
        db.execute("DELETE FROM runtime_requests WHERE actor='old'", [])?;
        add_review_tx(db, "t", &snapshot)?;
        assert_eq!(db.query_row("SELECT json_extract(payload_json,'$.reason') FROM runtime_events
            WHERE task_id='t' AND type='REVIEW_NOT_REQUIRED'", [], |r| r.get::<_,String>(0))?,
            "no_changes_since_approved_review");
        db.execute_batch("ROLLBACK TO without_historical_receipt; RELEASE without_historical_receipt")?;

        db.execute_batch("SAVEPOINT same_as_baseline")?;
        add_review_tx(db, "t", &evidence('a'))?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Reviewing, 2));
        db.execute_batch("ROLLBACK TO same_as_baseline; RELEASE same_as_baseline")?;

        add_review_tx(db, "t", &snapshot)?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Reviewing, 2));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type='REVIEW_NOT_REQUIRED'", [], |r| r.get::<_,i64>(0))?, 0);
        bind(db,"_review_1","ar","xr","cr")?;
        let files = std::collections::BTreeMap::from([("src/lib.rs".into(), "c".repeat(64))]);
        reconciliation::record_baseline_manifest_tx(db, "t", &"a".repeat(64), &files)?;
        let mut packet = reconciliation::review_packet_tx(db, "t", "_review_1",
            Some(&files), snapshot.ignored_digest.as_deref(), &files)?;
        let binding = packet["review_binding"].take();
        assert_eq!(binding["kind"], "checkout");
        event_tx(db,"t","REVIEW_PACKET",json!({"assignment_ref":"ar","binding":binding,"packet":packet}))?;
        start_review_tx(db,"t","ar",&snapshot)?;
        publish(db,"ar","review")?;
        record_result_tx(db,"t","ar",&json!({"report_ref":"review","summary":"Approved","checks":[],"verdict":"APPROVE"}),&snapshot)?;
        db.execute("UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",[])?;
        retain_check_tx(db,"t",&owner,"fresh",&["cargo".into(),"test".into()],
            &CommandObservation{complete:true,exit_code:Some(0),receipt_ref:"fresh-check".into()},&snapshot)?;
        assert!(record_verification_tx(db,"t",&["fresh".into()],&snapshot)?);
        db.execute("UPDATE runtime_tasks SET synthesis='Done' WHERE task_id='t'",[])?;
        Ok(())
    }).unwrap();
    for invalid in [
        "UPDATE runtime_requests SET result_json=json_set(result_json,'$.settled',json('false')) WHERE actor='old'",
        "UPDATE runtime_requests SET result_json=json_set(result_json,'$.tool_call_ref','different') WHERE actor='old'",
        "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.revision',2) WHERE type='ASSIGNMENT_CREATED'",
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) SELECT task_id,type,actor,payload_json,created_at FROM runtime_events WHERE type='ASSIGNMENT_CREATED'",
        "DELETE FROM runtime_events WHERE type='RUNTIME_UNCERTAINTY_RECORDED'",
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES ('t','VERIFICATION_ENVIRONMENT_WAIT','runtime','{}','now')",
        "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.binding','task_files') WHERE type='REVIEW_STARTED'",
        "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.result.verdict','INCOMPLETE') WHERE type='WORKER_COMPLETED'",
        "DELETE FROM runtime_requests WHERE actor='runtime-verifier'",
        "INSERT INTO runtime_requests VALUES ('t','current','other','draft_write','-','{}')",
    ] {
        store.write(|db| {
            db.execute_batch("SAVEPOINT invalid_history")?;
            assert!(db.execute(invalid,[])? > 0);
            assert_eq!(complete_tx(db,"t",&snapshot).unwrap_err().code(),"completion_effect_unsettled","{invalid}");
            db.execute_batch("ROLLBACK TO invalid_history; RELEASE invalid_history")?;
            Ok(())
        }).unwrap();
    }
    store.write(|db| complete_tx(db, "t", &snapshot)).unwrap();
    assert_eq!(state(&store), "COMPLETED");
    store.read(|db| {
        assert_eq!(automatic::unknown_effects(db,"t")?.len(),1);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='HISTORICAL_COMMANDS_REVIEWED'
            AND json_extract(payload_json,'$.historical_commands')=1 AND json_extract(payload_json,'$.outcomes_known')=0",
            [],|r|r.get::<_,i64>(0))?,1);
        let unchanged:String=db.query_row("SELECT result_json FROM runtime_requests WHERE actor='old'",[],|r|r.get(0))?;
        assert_eq!(unchanged,receipt.to_string());
        Ok(())
    }).unwrap();
}

// Mirrors tests/test_runtime_task_machine.py::test_an_unobservable_project_always_requires_review.
#[test]
fn unavailable_project_is_never_a_no_change_waiver() {
    let (_p, s, _) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    e.project_digest = None;
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "REVIEWING");
}
// Mirrors tests/test_runtime_task_machine.py::test_a_fix_cycle_without_new_changes_is_still_reviewed.
#[test]
fn fix_cycles_cannot_waive_review_and_review_limit_stops() {
    use cortex_core::lifecycle::automatic;

    let (_p, s, _) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db|{
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'old-review','worker-code-reviewer','review','[]','[\"**\"]','review','completed',NULL,'{}')",[])?;
        db.execute("UPDATE runtime_tasks SET review_cycle=3",[])?;
        settle_fixture_attempt(db, "xa", "c")?;
        add_review_tx(db,"t",&e)?;
        let pending = automatic::owed(db, "t")?.expect("review limit needs a coordinator decision");
        assert_eq!(pending.evidence["reason"], "review_cycle_limit");
        assert_eq!(pending.evidence["strategy_owner"], "coordinator");
        assert_eq!(pending.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_none());
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND stage='review'",
            [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }).unwrap();
    assert_eq!(state(&s), "RECOVERING");
    assert_eq!(
        s.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='REVIEW_NOT_REQUIRED'",
            [],
            |r| r.get::<_, i64>(0)
        )?))
        .unwrap(),
        0
    );
}
// Mirrors tests/test_runtime_task_machine.py::test_an_earlier_revisions_unreviewed_change_still_requires_review.
#[test]
fn replan_cannot_replace_first_execution_baseline() {
    let (_p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        event_tx(
            db,
            "t",
            "EXECUTION_BASELINE",
            json!({"revision":1,"kind":"observed","revision_digest":"b".repeat(64),"head":"head"}),
        )?;
        add_review_tx(db, "t", &e)
    })
    .unwrap();
    assert_eq!(state(&s), "REVIEWING");
}
// Mirrors tests/test_runtime_task_machine.py::test_cannot_skip_review_or_complete_with_chat.
#[test]
fn permissive_guard_cannot_complete_or_replace_runtime_certification() {
    struct Allow;
    impl TransitionGuards for Allow {
        fn before_transition(
            &self,
            _: &Transaction<'_>,
            _: &str,
            _: TaskState,
            _: TaskState,
        ) -> CoreResult<()> {
            Ok(())
        }
    }
    let p = Project::new();
    let s = p.open();
    let m = TaskMachine::new(&s);
    let o = m.create("t", "goal", "o").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='ANSWER_READY',synthesis='chat'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        m.transition("t", &o, "bypass", TaskState::Completed, None, &Allow)
            .unwrap_err()
            .code(),
        "runtime_completion_required"
    );
    assert_eq!(state(&s), "ANSWER_READY");
}
// Mirrors tests/test_runtime_task_machine.py::test_direct_answer_is_runtime_completed_and_cannot_bypass_a_plan.
#[test]
fn informational_answer_requires_exact_receipt_and_no_plan() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "o").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
        submit_answer_tx(db, "t", "An answer")
    })
    .unwrap();
    s.write(|db| complete_tx(db, "t", &EvidenceSnapshot::default()))
        .unwrap();
    assert_eq!(state(&s), "COMPLETED");
    let (_p, s, _) = setup();
    assert_eq!(
        s.write(|db| submit_answer_tx(db, "t", "Skip work"))
            .unwrap_err()
            .code(),
        "direct_answer_not_allowed"
    );
}
// Mirrors tests/test_runtime_task_machine.py::test_a_failed_verification_goes_back_to_the_coordinator_to_repair.
#[test]
fn failed_verification_returns_to_planning_and_does_not_count_as_pass() {
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db| {
        add_review_tx(db, "t", &e)?;
        retain_check_tx(
            db,
            "t",
            &o,
            "fail",
            &["true".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(1),
                receipt_ref: "failed-check".into(),
            },
            &e,
        )?;
        assert!(!record_verification_tx(db, "t", &["fail".into()], &e)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "PLANNING");
}
// Mirrors tests/test_runtime_task_machine.py::test_cannot_skip_review_or_complete_with_chat;\n// expands the artifact/liveness/latest-verification gates of state.py::_work_invariants.
#[test]
fn final_gate_rejects_artifact_digest_liveness_and_latest_failure() {
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    verified(&s, &o, &e);
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "workers_still_live_or_unknown"
    );
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    e.artifacts.insert("r".into(), "d".repeat(64));
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_artifact_changed_or_missing"
    );
    e.artifacts.insert("r".into(), "f".repeat(64));
    e.project_digest = Some("b".repeat(64));
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_project_revision_changed"
    );
    e.project_digest = Some("a".repeat(64));
    s.write(|db| {
        event_tx(db, "t", "VERIFICATION_FAILED", json!({"revision":1}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_verification_missing"
    );
}
#[test]
fn ordinary_owner_scope_reduction_executes_and_verifies_only_the_second_action() {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s)
        .create("t", "Create both files", "owner")
        .unwrap();
    let first_check = json!(["test", "-f", "first.txt"]);
    let second_check = json!(["test", "-f", "second.txt"]);
    let node = |id: &str, dependencies: &[&str]| {
        json!({
            "id":id,"objective":format!("Create {id}.txt"),"role":"backend-dev",
            "scope":[format!("{id}.txt")],"dependencies":dependencies,
            "delivers":[id],"competencies":["backend"]
        })
    };
    let old = json!({
        "tasks":[node("first", &[]),node("second", &["first"])],
        "outcomes":[{"id":"second","statement":"Create second.txt."},
                    {"id":"first","statement":"Create first.txt."}],
        "verification":[first_check,second_check],
        "verification_outcomes_by_command":[
            {"argv":first_check,"outcomes":["first"]},{"argv":second_check,"outcomes":["second"]}
        ]
    });
    let mut remaining = node("second", &[]);
    remaining["id"] = json!("second_after_scope");
    let new = json!({"tasks":[remaining],"outcomes":[{"id":"second"}],
        "verification":[second_check]});
    let source = "owner-narrowed";
    let argv: Vec<Vec<String>> = s
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            plan::accept_tx(db, "t", "coordinator", "initial", &old)?;
            event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({
                    "request":source,"delivery":"boundary",
                    "text":"первое действие исключаю, выполнить только второе"
                }),
            )?;
            assert!(steering::apply_pending_tx(db, "t")?);
            event_tx(db, "t", "STEERING_DELIVERED", json!({"request":source}))?;
            plan::accept_tx(db, "t", "coordinator", "narrowed", &new)?;
            let stored: Value = serde_json::from_str(&db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get::<_, String>(0),
            )?)?;
            assert_eq!(stored["tasks"].as_array().unwrap().len(), 1);
            assert_eq!(stored["tasks"][0]["id"], "second_after_scope");
            assert_eq!(stored["tasks"][0]["dependencies"], json!([]));
            assert_eq!(stored["verification"], json!([second_check]));
            execution_baseline_tx(db, "t", &evidence('a'))?;
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                [],
            )?;
            bind(db, "second_after_scope", "a", "xa", "c")?;
            verification_commands(db, "t", &stored)
        })
        .unwrap();

    std::fs::write(p.0.join("second.txt"), "second action complete").unwrap();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "REVIEWING");
    e.artifacts.insert("review".into(), "e".repeat(64));
    s.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &e)?;
        publish(db, "ar", "review")?;
        record_result_tx(
            db,
            "t",
            "ar",
            &json!({"report_ref":"review","summary":"Approved",
            "checks":[],"verdict":"APPROVE","goal_coverage":[{"id":"second","delivered":true}]}),
            &e,
        )?;
        review::advance_tx(db, "t")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "VERIFYING");
    assert_eq!(argv.len(), 1);
    let status = std::process::Command::new(&argv[0][0])
        .args(&argv[0][1..])
        .current_dir(&p.0)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!p.0.join("first.txt").exists());
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    e.workers
        .insert("xr".into(), ProcessObservation::ConfirmedExited);
    s.write(|db| {
        retain_check_tx(
            db,
            "t",
            &o,
            "check",
            &argv[0],
            &CommandObservation {
                complete: true,
                exit_code: status.code(),
                receipt_ref: "second-action-check".into(),
            },
            &e,
        )?;
        assert!(record_verification_tx(db, "t", &["check".into()], &e)?);
        reconciliation::submit_synthesis_tx(
            db,
            "t",
            &json!({
                "text":"Создан и проверен второй файл.",
                "outcomes":[{"id":"second","status":"done","evidence":"r"}]
            }),
        )?;
        complete_tx(db, "t", &e)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "COMPLETED");
}

// Mirrors tests/test_reviewer_verification_dedupe.py::test_reused_source_cannot_verify_two_checks.
#[test]
fn duplicate_or_consumed_verification_receipts_never_pass() {
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db| {
        add_review_tx(db, "t", &e)?;
        retain_check_tx(
            db,
            "t",
            &o,
            "one",
            &["true".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(0),
                receipt_ref: "same-receipt".into(),
            },
            &e,
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| record_verification_tx(db, "t", &["one".into(), "one".into()], &e))
            .unwrap_err()
            .code(),
        "verification_receipt_replayed"
    );
    s.write(|db| {
        assert!(record_verification_tx(db, "t", &["one".into()], &e)?);
        db.execute("UPDATE runtime_tasks SET state='VERIFYING'", [])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| record_verification_tx(db, "t", &["one".into()], &e))
            .unwrap_err()
            .code(),
        "verification_receipt_replayed"
    );
}
fn ask(s: &Store) -> Value {
    s.write(|db| {
        request_tx_bound(
            db,
            "t",
            "c",
            "ask",
            &[QuestionForm {
                question: "Choose".into(),
                description: None,
                options: vec!["One".into(), "Two".into()],
            }],
        )
    })
    .unwrap()
}
#[test]
fn failed_worker_question_keeps_one_exact_pending_decision() {
    use cortex_core::lifecycle::waits::{mediation, question_replay_tx, QuestionPresentation};
    let (_p, store, owner) = setup();
    let identity = cortex_core::channels::Identity {
        task: "t".into(),
        attempt: "xa".into(),
        principal: "worker".into(),
        epoch: 1,
        role: "worker".into(),
        profile: Some("worker-backend-dev".into()),
        stage: Some("execution".into()),
        read_only: false,
        assignment: Some("a".into()),
        session: Some("es-xa".into()),
    };
    let mut forms = vec![QuestionForm {
        question: "Which output?".into(),
        description: Some("Compare `./a.txt` and `./b.txt`.".into()),
        options: vec![
            json!({"label":"Detailed","detail":"Keep all notes","recommended":true}),
            json!("Brief"),
        ],
    }];
    let topics = [Some("Output".into())];
    let code = "worker_question_mediation_session_failed";
    let receipt = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                [],
            )?;
            mediation::record_failure(
                db,
                &identity,
                "c",
                "first",
                QuestionPresentation {
                    forms: &forms,
                    topics: &topics,
                },
                code,
            )
        })
        .unwrap();
    assert_eq!(receipt["error"], code);
    store.write(|db| {
        assert_eq!(
            question_replay_tx(db, "t", "c", "first", &forms, &topics)?,
            Some(receipt.clone()),
        );
        assert_eq!(
            mediation::failure_replay(
                db, &identity, "c", "new-key",
                QuestionPresentation { forms: &forms, topics: &topics },
            )?,
            Some(receipt.clone()),
        );
        forms[0].options.swap(0, 1);
        assert!(question_replay_tx(db, "t", "c", "first", &forms, &topics).is_err());
        assert_eq!(
            mediation::failure_replay(
                db, &identity, "c", "changed",
                QuestionPresentation { forms: &forms, topics: &topics },
            )?,
            None,
        );
        let pending = mediation::coordinator_pending(db, "t")?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["mediation_ref"], receipt["mediation_ref"]);
        assert_eq!(pending[0]["original_questions"], json!([{
            "topic":"Output",
            "question":"Which output?",
            "description":"Compare `./a.txt` and `./b.txt`.",
            "options":[{"label":"Detailed","detail":"Keep all notes","recommended":true},"Brief"]
        }]));
        assert!(pending[0].get("channel_id").is_none());
        assert_eq!(db.query_row("SELECT count(*) FROM pending_questions", [], |row| row.get::<_, i64>(0))?, 0);
        db.execute("UPDATE runtime_nodes SET status='failed' WHERE task_id='t' AND node_id='n'", [])?;
        cortex_core::lifecycle::obstacles::classify_failed_tx(db, "t")?;
        let trigger = cortex_core::lifecycle::obstacles::decision_trigger(db, "t", None)?.unwrap();
        assert_eq!(trigger.assignment, "a");
        assert_eq!(trigger.mediation.unwrap()["original_questions"], pending[0]["original_questions"]);
        use cortex_core::{channels::{issue_tx, Principal}, lifecycle::obstacles};
        let coordinator = issue_tx(db, "t", &owner, Principal::OwnerDecision { obstacle: &trigger.obstacle })?;
        // The coordinator deliberately forwarded the retained choice, but could
        // not produce task-language copy.
        obstacles::ask_decision_with_language_tx(
            db, "t", &coordinator.channel_id, "ask",
            &json!({"question":"Which output?","description":"Compare `./a.txt` and `./b.txt`.",
                "options":[{"label":"Detailed","detail":"Keep all notes"},"Brief"],"recommended":1}),
            false,
        )?;
        let (question, options): (String, String) = db.query_row(
            "SELECT text,options_json FROM pending_questions WHERE task_id='t' AND assignment_ref='a'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let original = &pending[0]["original_questions"][0];
        assert_eq!(question, original["question"]);
        assert_eq!(serde_json::from_str::<Value>(&options)?, original["options"]);
        let opening: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='USER_QUESTION_REQUESTED'",
            [], |row| row.get(0),
        )?;
        let opening: Value = serde_json::from_str(&opening)?;
        assert_eq!(opening["description"], original["description"]);
        assert_eq!(opening["topic"], original["topic"]);
        assert_eq!(opening["mediation_ref"], receipt["mediation_ref"]);
        assert_eq!(opening["asked_by"], "backend-dev");
        assert_eq!(opening["fallback_reason"], "worker_question_mediation_invalid_translation");
        assert!(mediation::coordinator_pending(db, "t")?.is_empty());
        let source: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='WORKER_QUESTION_SOURCE_RECORDED'",
            [], |row| row.get(0),
        )?;
        let mut expected = original.clone();
        expected["question_id"] = opening["question_id"].clone();
        assert_eq!(serde_json::from_str::<Value>(&source)?, expected);
        Ok(())
    }).unwrap();
}

#[test]
fn interrupted_worker_question_consultation_cannot_open_an_owner_card_after_reopen() {
    use cortex_core::{
        channels::{self, Identity, Principal},
        lifecycle::{
            obstacles,
            waits::{question_consultation, QuestionPresentation},
        },
    };
    let (project, store, owner) = setup();
    let worker = Identity {
        task: "t".into(),
        attempt: "xa".into(),
        principal: "worker".into(),
        epoch: 1,
        role: "worker".into(),
        profile: Some("worker-backend-dev".into()),
        stage: Some("execution".into()),
        read_only: false,
        assignment: Some("a".into()),
        session: Some("es-xa".into()),
    };
    let forms = [QuestionForm {
        question: "Keep the original output?".into(),
        description: None,
        options: vec![json!("Yes"), json!("No")],
    }];
    let (proposal, coordinator) = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                [],
            )?;
            db.execute(
                "UPDATE trusted_channels SET assignment_id='a' WHERE channel_id='c'",
                [],
            )?;
            let source = || QuestionPresentation {
                forms: &forms,
                topics: &[],
            };
            let proposal = question_consultation::request(db, &worker, "c", "one", source())?;
            assert_eq!(
                question_consultation::request(db, &worker, "c", "alias", source())?,
                proposal
            );
            let coordinator = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::OwnerDecision {
                    obstacle: &proposal,
                },
            )?;
            assert!(
                obstacles::decision_trigger(db, "t", Some(&proposal))?
                    .unwrap()
                    .started
            );
            Ok((proposal, coordinator.channel_id))
        })
        .unwrap();
    drop(store);
    let reopened = project.open();
    reopened
        .write(|db| {
            let current = obstacles::decision_trigger(db, "t", Some(&proposal))?.unwrap();
            assert!(current.started);
            assert_eq!(current.assignment, "a");
            assert!(obstacles::fallback_decision_tx(
                db,
                "t",
                &proposal,
                "interrupted_turn"
            )?);
            assert!(!obstacles::fallback_decision_tx(
                db,
                "t",
                &proposal,
                "no_decision"
            )?);
            let explicit = json!({"worker_question_ref":proposal,"request_key":"late"});
            assert_eq!(
                question_consultation::resolve(
                    db,
                    "t",
                    &coordinator,
                    "late",
                    "user_question_request",
                    &explicit
                )
                .unwrap_err()
                .code(),
                "worker_question_consultation_not_current"
            );
            assert_eq!(
                question_consultation::outcome(db, "t", &proposal)?.unwrap()["disposition"],
                "unresolved"
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM pending_questions", [], |row| row
                    .get::<_, i64>(0))?,
                0
            );
            assert!(obstacles::decision_trigger(db, "t", Some(&proposal))?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn mediated_question_preserves_worker_identity_and_replays_one_owner_card() {
    use cortex_core::lifecycle::waits::{
        answer_selected_tx, answered_question_tx, question_replay_tx, request_mediated_question_tx,
        QuestionPresentation,
    };
    let (_p, s, _) = setup();
    let source = vec![QuestionForm {
        question: "Which output?".into(),
        description: Some("Compare the current outputs.".into()),
        options: vec!["Detailed".into(), "Brief".into()],
    }];
    let shown = vec![QuestionForm {
        question: "Какой вариант вывода выбрать?".into(),
        description: Some("Сравните текущие результаты.".into()),
        options: vec!["Подробный".into(), "Краткий".into()],
    }];
    s.write(|db| {
        let receipt = request_mediated_question_tx(
            db,
            "t",
            "c",
            "ask",
            QuestionPresentation {
                forms: &source,
                topics: &[],
            },
            QuestionPresentation {
                forms: &shown,
                topics: &[],
            },
        )?;
        // The service dies after publishing the worker card.  The replacement
        // channel has a new attempt and session, but the same assignment and
        // logical request key.  Recovery must return the one open card.
        // Keep the old card open while the service replaces its worker
        // channel/attempt.  This is the durable state left by a restart.
        db.execute(
            "UPDATE trusted_channels SET channel_id='c2',attempt_id='xb',revoked_at=NULL WHERE channel_id='c'",
            [],
        )?;
        db.execute(
            "UPDATE delegation_provisioning SET attempt_id='xb',channel_id='c2',engine_session_ref='es-xb',step='ready',status='ready' WHERE idempotency_key='a'",
            [],
        )?;
        let mut interrupted = waits::projection_tx(db, "t")?.pop().unwrap();
        interrupted["continuation_required"] = json!(true);
        interrupted["reason"] = json!("native_session_lost");
        interrupted["status"] = json!("orphaned");
        waits::change_tx(db, &mut interrupted)?;
        let recovered = request_mediated_question_tx(
            db,
            "t",
            "c2",
            "ask-restarted",
            QuestionPresentation { forms: &source, topics: &[] },
            QuestionPresentation { forms: &shown, topics: &[] },
        )?;
        assert_eq!(recovered["question_id"], receipt["question_id"]);
        assert_eq!(recovered["status"], "waiting_for_answer");
        assert_eq!(db.query_row("SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(
            question_replay_tx(db, "t", "c", "ask", &source, &[])?,
            Some(receipt.clone())
        );
        let changed = [QuestionForm {
            description: Some("Compare the archived outputs.".into()),
            ..source[0].clone()
        }];
        assert_eq!(
            question_replay_tx(db, "t", "c", "ask", &changed, &[])
                .unwrap_err()
                .code(),
            "payload_conflict"
        );
        assert_eq!(
            question_replay_tx(db, "t", "c", "ask", &shown, &[])
                .unwrap_err()
                .code(),
            "payload_conflict"
        );
        let id = receipt["question_id"].as_str().unwrap();
        assert_eq!(receipt["questions"][0]["question"], shown[0].question);
        assert_eq!(
            receipt["questions"][0]["description"].as_str(),
            shown[0].description.as_deref()
        );
        let owner_copy: (String, String) = db.query_row(
            "SELECT text, options_json FROM pending_questions WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(owner_copy.0, shown[0].question);
        assert!(!owner_copy.1.contains("Brief"));
        assert!(answer_selected_tx(
            db,
            "t",
            id,
            "Краткий\n\nДобавьте ссылку",
            "text",
            Some("owner"),
            Some(1)
        )?);
        let claim = claim_tx(db, "t", "a", "es-xb")?.unwrap();
        assert_eq!(claim["answer"], "Brief\n\nДобавьте ссылку");
        assert!(claim_tx(db, "t", "a", "es-xb")?.is_none());
        let recorded: String = db.query_row(
            "SELECT answer_text FROM pending_questions WHERE id=?",
            [id],
            |row| row.get(0),
        )?;
        assert_eq!(recorded, "Краткий\n\nДобавьте ссылку");
        let related = answered_question_tx(db, "t", &source[0], None)?.unwrap();
        assert_eq!(related, (id.into(), "Brief\n\nДобавьте ссылку".into()));
        assert!(answered_question_tx(db, "t", &changed[0], None)?.is_none());
        Ok(())
    })
    .unwrap();
}

#[test]
fn restarted_worker_question_with_changed_description_is_a_new_card() {
    let (_p, s, _) = setup();
    s.write(|db| {
        let original = [QuestionForm {
            question: "Choose output".into(),
            description: Some("Current output".into()),
            options: vec!["Keep".into(), "Drop".into()],
        }];
        let first = request_tx_bound(db, "t", "c", "original", &original)?;
        let mut interrupted = waits::projection_tx(db, "t")?.pop().unwrap();
        interrupted["continuation_required"] = json!(true);
        interrupted["reason"] = json!("native_session_lost");
        interrupted["status"] = json!("orphaned");
        waits::change_tx(db, &mut interrupted)?;
        db.execute(
            "UPDATE trusted_channels SET channel_id='c2',attempt_id='xb',revoked_at=NULL WHERE channel_id='c'",
            [],
        )?;
        db.execute(
            "UPDATE delegation_provisioning SET attempt_id='xb',channel_id='c2',engine_session_ref='es-xb',step='ready',status='ready' WHERE idempotency_key='a'",
            [],
        )?;
        let changed = [QuestionForm {
            description: Some("Archived output".into()),
            ..original[0].clone()
        }];
        let second = request_tx_bound(db, "t", "c2", "changed", &changed)?;
        assert_ne!(first["question_id"], second["question_id"]);
        let statuses: Vec<String> = db
            .prepare("SELECT status FROM pending_questions WHERE task_id='t' ORDER BY created_at, id")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        assert_eq!(statuses, vec!["cancelled", "open"]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn restarted_question_group_with_stale_member_is_not_partially_rebound() {
    let (_p, s, _) = setup();
    s.write(|db| {
        let forms = [
            QuestionForm {
                question: "First decision".into(),
                description: None,
                options: vec!["A".into(), "B".into()],
            },
            QuestionForm {
                question: "Second decision".into(),
                description: None,
                options: vec!["C".into(), "D".into()],
            },
        ];
        let first = request_tx_bound(db, "t", "c", "group", &forms)?;
        let first_ids: Vec<String> = first["questions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|question| question["question_id"].as_str().unwrap().to_owned())
            .collect();
        let mut interrupted = waits::projection_tx(db, "t")?.pop().unwrap();
        interrupted["continuation_required"] = json!(true);
        interrupted["reason"] = json!("native_session_lost");
        interrupted["status"] = json!("orphaned");
        waits::change_tx(db, &mut interrupted)?;
        db.execute(
            "UPDATE pending_questions SET status='cancelled' WHERE task_id='t' AND id=?",
            [&first_ids[1]],
        )?;
        db.execute(
            "UPDATE trusted_channels SET channel_id='c2',attempt_id='xb',revoked_at=NULL WHERE channel_id='c'",
            [],
        )?;
        db.execute(
            "UPDATE delegation_provisioning SET attempt_id='xb',channel_id='c2',engine_session_ref='es-xb',step='ready',status='ready' WHERE idempotency_key='a'",
            [],
        )?;
        let replacement = request_tx_bound(db, "t", "c2", "group-retry", &forms)?;
        let replacement_ids: Vec<&str> = replacement["questions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|question| question["question_id"].as_str().unwrap())
            .collect();
        assert!(replacement_ids.iter().all(|id| !first_ids.iter().any(|old| old == id)));
        Ok(())
    })
    .unwrap();
}

#[test]
fn retry_after_boot_preserves_the_orphaned_question_for_one_delivery() {
    use cortex_core::scheduler::retry;
    let (_p, store, _) = setup();
    store
        .write(|db| {
            let forms = [QuestionForm {
                question: "Choose handoff".into(),
                description: None,
                options: vec!["Keep".into(), "Drop".into()],
            }];
            let original = request_tx_bound(db, "t", "c", "handoff", &forms)?;
            let mut wait = waits::current_tx(db, "t", "a")?.unwrap();
            wait["continuation_required"] = json!(true);
            wait["reason"] = json!("native_session_lost");
            wait["status"] = json!("orphaned");
            waits::change_tx(db, &mut wait)?;
            db.execute(
                "UPDATE trusted_channels SET revoked_at='boot' WHERE channel_id='c'",
                [],
            )?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key='a'",
                [],
            )?;
            retry::retry_lost_tx(
                db,
                "t",
                &retry::RetryObservation {
                    assignment: "a",
                    attempt: Some("xa"),
                    process: ProcessObservation::ConfirmedExited,
                    now: 1.0,
                    window: retry::RetryWindow::default(),
                },
            )?;
            let orphan = waits::projection_tx(db, "t")?.pop().unwrap();
            assert_eq!(orphan["reason"], "native_session_lost");
            assert_eq!(orphan["wait_id"], original["wait_id"]);
            assert!(waits::restart_question_current(db, &orphan)?);
            assert!(answer_selected_tx(
                db,
                "t",
                original["question_id"].as_str().unwrap(),
                "Keep",
                "text",
                Some("owner"),
                Some(0)
            )?);
            bind(db, "n", "replacement", "xb", "c2")?;
            let rebound = request_tx_bound(db, "t", "c2", "new-handoff", &forms)?;
            assert_eq!(rebound["question_id"], original["question_id"]);
            assert_eq!(
                claim_tx(db, "t", "replacement", "es-xb")?.unwrap()["answer"],
                "Keep"
            );
            assert!(claim_tx(db, "t", "replacement", "es-xb")?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn worker_answer_during_restart_gap_reaches_replacement_once() {
    let (_p, s, _) = setup();
    s.write(|db| {
        let forms = [QuestionForm {
            question: "Choose handoff".into(),
            description: None,
            options: vec!["Keep".into(), "Drop".into()],
        }];
        let first = request_tx_bound(db, "t", "c", "handoff", &forms)?;
        let id = first["question_id"].as_str().unwrap().to_owned();
        let mut interrupted = waits::projection_tx(db, "t")?.pop().unwrap();
        interrupted["continuation_required"] = json!(true);
        interrupted["reason"] = json!("native_session_lost");
        interrupted["status"] = json!("orphaned");
        waits::change_tx(db, &mut interrupted)?;
        db.execute(
            "UPDATE trusted_channels SET revoked_at='restart' WHERE channel_id='c'",
            [],
        )?;
        assert!(answer_selected_tx(
            db, "t", &id, "Keep", "text", Some("owner"), Some(0)
        )?);
        db.execute(
            "UPDATE trusted_channels SET channel_id='c2',attempt_id='xb',revoked_at=NULL WHERE channel_id='c'",
            [],
        )?;
        db.execute(
            "UPDATE delegation_provisioning SET attempt_id='xb',channel_id='c2',engine_session_ref='es-xb',step='ready',status='ready' WHERE idempotency_key='a'",
            [],
        )?;
        let resumed = request_tx_bound(db, "t", "c2", "handoff-retry", &forms)?;
        assert_eq!(resumed["question_id"], id);
        let wait = waits::projection_tx(db, "t")?.pop().unwrap();
        assert_eq!(wait["status"], "ready");
        assert_eq!(wait["continuation_required"], false);
        let claim = claim_tx(db, "t", "a", "es-xb")?.unwrap();
        assert_eq!(claim["answer"], "Keep");
        assert!(claim_tx(db, "t", "a", "es-xb")?.is_none());
        Ok(())
    })
    .unwrap();
}

// Mirrors tests/test_worker_wait_continuation.py::test_answer_and_single_continuation_claim_commit_atomically.
#[test]
fn answer_and_one_claim_are_atomic_and_assignment_local() {
    let (_p, s, _) = setup();
    let q = ask(&s);
    s.write(|db| {
        assert!(check_mutation_tx(db, "t", "a").is_err());
        assert!(check_mutation_tx(db, "t", "sibling").is_ok());
        assert!(answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "One",
            "text",
            Some("incoming")
        )?);
        assert!(!answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Two",
            "text",
            None
        )?);
        let claim = claim_tx(db, "t", "a", "es-xa")?.unwrap();
        assert_eq!(claim["answer"], "One");
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        assert!(finish_tx(
            db,
            "t",
            claim["wait"]["wait_id"].as_str().unwrap(),
            claim["wait"]["delivery_id"].as_str().unwrap(),
            None
        )?);
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "EXECUTING");
}
// Mirrors tests/test_worker_wait_continuation.py::test_wrong_session_or_ambiguous_started_delivery_is_never_replayed.
#[test]
fn wrong_session_or_recovered_delivery_is_orphaned_never_replayed() {
    for wrong_session in [true, false] {
        let (_p, s, _) = setup();
        let q = ask(&s);
        s.write(|db| {
            answer_tx(
                db,
                "t",
                q["question_id"].as_str().unwrap(),
                "One",
                "elicitation",
                None,
            )?;
            let claim = claim_tx(db, "t", "a", if wrong_session { "wrong" } else { "es-xa" })?;
            assert_eq!(claim.is_none(), wrong_session);
            recover_deliveries_tx(db, "t")?;
            assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
            assert_eq!(projection_tx(db, "t")?[0]["status"], "orphaned");
            Ok(())
        })
        .unwrap();
    }
}
// Mirrors tests/test_worker_wait_continuation.py::test_late_answers_cannot_revive_stopped_or_replaced_workers.
#[test]
fn individual_stop_cancels_wait_without_releasing_capacity_or_sibling() {
    let (_p, s, _) = setup();
    let q = ask(&s);
    s.write(|db| {
        stop_assignment_tx(db, "t", "a", "stop")?;
        assert!(!answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Late",
            "text",
            None
        )?);
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "EXECUTING");
}
// Mirrors tests/test_workspace_pause.py::test_pause_resume_survives_store_restart_and_preserves_question
// and ::test_paused_worker_decision_cannot_be_claimed_answered_or_cancelled_by_polling.
#[test]
fn pause_restart_resume_preserves_decision_but_fences_old_session() {
    let (p, s, o) = setup();
    let q = ask(&s);
    s.write(|db| owner_pause_tx(db, "t", &o, "pause", false, 0))
        .unwrap();
    assert_eq!(state(&s), "PAUSED");
    s.write(|db| {
        interrupt_tx(db, "t")?;
        assert!(!answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "One",
            "text",
            None
        )?);
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        Ok(())
    })
    .unwrap();
    drop(s);
    let s = p.open();
    let v = s.write(|db| pause_version_tx(db, "t")).unwrap();
    assert_eq!(
        s.write(|db| owner_pause_tx(db, "t", &o, "stale", true, v - 1))
            .unwrap_err()
            .code(),
        "stale_version"
    );
    s.write(|db| owner_pause_tx(db, "t", &o, "resume", true, v))
        .unwrap();
    s.write(|db| {
        assert!(answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "One",
            "text",
            None
        )?);
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        assert_eq!(projection_tx(db, "t")?[0]["status"], "ready");
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "EXECUTING");
}

#[test]
fn resume_after_claimed_command_delivers_recorded_exit_to_same_branch() {
    use cortex_core::{channels::Identity, recovery_context, scheduler::retry};

    let (_p, store, owner) = setup();
    store.write(|db| {
        let worker = Identity {
            task: "t".into(),
            attempt: "xa".into(),
            principal: "thread".into(),
            epoch: owner.epoch,
            role: "worker".into(),
            profile: Some("worker-backend-dev".into()),
            stage: Some("execution".into()),
            read_only: false,
            assignment: Some("a".into()),
            session: Some("es-xa".into()),
        };
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'sibling','worker-backend-dev','Done','[]','[]','execution','completed',NULL,?)",
            [json!({"status":"completed","report_ref":"retained"}).to_string()],
        )?;
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t','run','c','command_run','bound',?)",
            [json!({"tool_call_ref":"selected","complete":false}).to_string()],
        )?;
        let requested = request_command_tx(db, &worker, "c", "es-xa", "selected", "wait")?;
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor='c' AND request_key='run'",
            [json!({"tool_call_ref":"selected","settled":true,"complete":true,
                "exit_code":1,"output_complete":true,"large_output_id":"retained-output"}).to_string()],
        )?;
        let mut wait = current_tx(db, "t", "a")?.unwrap();
        refresh_command_tx(db, &mut wait, false)?;
        let claimed = claim_tx(db, "t", "a", "es-xa")?.unwrap();
        assert_eq!(claimed["wait"]["wait_id"], requested["wait_id"]);
        assert_eq!(claimed["wait"]["command_outcome"]["exit_code"], 1);
        owner_pause_tx(db, "t", &owner, "pause-command", false, 0)?;
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='c'", [])?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key='a'", [])?;
        assert!(!active_delivery_unknown_tx(db, "t")?);
        let version = pause_version_tx(db, "t")?;
        let resumed = owner_pause_tx(db, "t", &owner, "resume-command", true, version)?;
        assert_eq!(resumed["state"], "EXECUTING");
        let wait = &projection_tx(db, "t")?[0];
        assert_eq!(wait["status"], "orphaned");
        assert_eq!(wait["reason"], "command_continuation_interrupted");
        assert!(!finish_tx(db, "t", wait["wait_id"].as_str().unwrap(),
            claimed["wait"]["delivery_id"].as_str().unwrap(), None)?);
        retry::retry_lost_tx(db, "t", &retry::RetryObservation {
            assignment: "a",
            attempt: Some("xa"),
            process: ProcessObservation::ConfirmedExited,
            now: 1.0,
            window: retry::RetryWindow::default(),
        })?;
        bind(db, "n", "replacement", "new-attempt", "new-channel")?;
        let capsule = recovery_context::snapshot_for(db, "t", Some("replacement"))?;
        let outcome = &capsule["command_wait_history"]["recent"][0];
        assert_eq!(outcome["historical_command_ref"], "selected");
        assert_eq!(outcome["command_reference_available"], false);
        assert!(outcome.get("tool_call_ref").is_none());
        assert!(outcome["outcome"].get("tool_call_ref").is_none());
        assert_eq!(outcome["attempt"], "xa");
        assert_eq!(outcome["outcome"]["exit_code"], 1);
        assert_eq!(outcome["outcome"]["large_output_id"], "retained-output");
        let (revision, sibling): (i64, String) = db.query_row(
            "SELECT t.revision,n.status FROM runtime_tasks t JOIN runtime_nodes n USING(task_id)
             WHERE t.task_id='t' AND n.node_id='sibling'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((revision, sibling.as_str()), (1, "completed"));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='command_run'",
            [], |row| row.get::<_, i64>(0))?, 1);
        Ok(())
    }).unwrap();
}

#[test]
fn resume_after_claimed_owner_answer_keeps_unknown_delivery_barrier() {
    let (_p, store, owner) = setup();
    let question = ask(&store);
    store.write(|db| {
        assert!(answer_tx(
            db, "t", question["question_id"].as_str().unwrap(), "One", "text", None,
        )?);
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_some());
        let current_id = current_tx(db, "t", "a")?.unwrap()["wait_id"].clone();
        let mut stale = json!({
            "task_id":"t","wait_id":"stale","assignment_ref":"a",
            "attempt_id":"old-attempt","revision":1,"status":"resuming",
            "owner_epoch":1,"delivery_id":"old-delivery",
        });
        change_tx(db, &mut stale)?;
        owner_pause_tx(db, "t", &owner, "pause-answer", false, 0)?;
        assert!(active_delivery_unknown_tx(db, "t")?);
        let version = pause_version_tx(db, "t")?;
        let resumed = owner_pause_tx(db, "t", &owner, "resume-answer", true, version)?;
        assert_eq!(resumed["state"], "RECOVERING");
        let resume_event: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='OWNER_TASK_RESUMED'",
            [],
            |row| row.get(0),
        )?;
        let resume_event: Value = serde_json::from_str(&resume_event)?;
        assert_eq!(resume_event["barrier"], "native_answer_delivery_outcome_unknown");
        let waits = projection_tx(db, "t")?;
        assert!(waits.iter().any(|wait| wait["wait_id"] == current_id && wait["status"] == "orphaned"));
        assert!(waits.iter().any(|wait| wait["wait_id"] == "stale" && wait["status"] == "orphaned"));
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        Ok(())
    }).unwrap();
}

#[test]
fn resume_after_claimed_stale_delivery_uses_exact_pause_binding() {
    for (revision, attempt, stage, node_status) in [
        (0, "xa", "execution", "running"),
        (1, "old-attempt", "execution", "running"),
        (1, "xa", "review", "running"),
        (1, "xa", "execution", "completed"),
    ] {
        let (_p, store, owner) = setup();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET stage=?,status=? WHERE assignment_ref='a'",
                    (stage, node_status),
                )?;
                let mut wait = json!({
                    "task_id":"t","wait_id":"stale","assignment_ref":"a",
                    "attempt_id":attempt,"revision":revision,"status":"resuming",
                    "owner_epoch":1,"delivery_id":"old-delivery",
                });
                change_tx(db, &mut wait)?;
                owner_pause_tx(db, "t", &owner, "pause-stale", false, 0)?;
                assert!(!active_delivery_unknown_tx(db, "t")?);
                let version = pause_version_tx(db, "t")?;
                let resumed = owner_pause_tx(db, "t", &owner, "resume-stale", true, version)?;
                assert_eq!(resumed["state"], "EXECUTING");
                let wait = &projection_tx(db, "t")?[0];
                assert_eq!(wait["status"], "orphaned");
                assert_eq!(wait["delivery_id"], "old-delivery");
                Ok(())
            })
            .unwrap();
    }
}

// The no-stop policy replaces the runtime stop question: a runtime stop is a
// continuation on the strategy ladder, never an owner question.
#[test]
fn a_runtime_stop_continues_instead_of_asking_the_owner() {
    use cortex_core::lifecycle::automatic;

    let (_p, s, _) = setup();
    s.write(|db| {
        assert_eq!(
            stop_tx(db, "t", "coordinator_prompt_failed")?,
            TaskState::Executing
        );
        assert!(automatic::deferred_technical_stop(db, "t")?);
        assert!(automatic::owed(db, "t")?.is_none());
        assert!(!automatic::resume_deferred_stop_tx(db, "t")?);
        settle_fixture_attempt(db, "xa", "c")?;
        assert!(automatic::resume_deferred_stop_tx(db, "t")?);
        assert!(!automatic::deferred_technical_stop(db, "t")?);
        let pending = automatic::owed(db, "t")?.expect("runtime continuation");
        assert_eq!(pending.evidence["reason"], "coordinator_prompt_failed");
        Ok(())
    })
    .unwrap();
    assert_eq!(support::count(&s, "pending_questions"), 0);
    assert_eq!(state(&s), "RECOVERING");
}
// Mirrors tests/test_recovery_cancellation_targets.py::test_recovery_cancels_and_terminates_only_the_assignments_that_were_live.
#[test]
fn recovery_captures_live_only_and_waits_for_confirmed_absence() {
    let (_p, s, _) = setup();
    s.write(|db|{
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'finished','worker-backend-dev','done','[]','[\"docs\"]','execution','completed','done','{}')",[])?;
        interrupt_tx(db,"t")?;
        assert_eq!(recovery_cancellations_tx(db,"t")?.1,["a"]);Ok(())
    }).unwrap();
    assert_eq!(
        s.write(|db| settle_recovery_tx(db, "t", TaskState::Planning))
            .unwrap_err()
            .code(),
        "lost_worker_termination_unconfirmed"
    );
    s.write(|db|{
        db.execute("INSERT INTO capacity_reservations VALUES ('cap','connection','t','a','xa','worker','released','now','now','process_exited')",[])?;
        settle_recovery_tx(db,"t",TaskState::Planning)?;
        assert!(recovery_cancellations_tx(db,"t")?.1.is_empty());Ok(())
    }).unwrap();
    assert_eq!(state(&s), "PLANNING");
}
// Mirrors tests/test_runtime_task_machine.py::test_new_plans_alone_cannot_renew_returns_forever.
#[test]
fn replans_and_coordinator_returns_are_durable_and_user_bounded() {
    let (_p, s, _) = setup();
    for i in 0..7 {
        let accepted = s
            .write(|db| {
                event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":i}))?;
                db.execute("UPDATE runtime_tasks SET state='EXECUTING'", [])?;
                return_to_coordinator_tx(db, "t", "worker_failed")
            })
            .unwrap();
        assert_eq!(accepted, i < 6);
    }
    s.write(|db| {
        event_tx(db, "t", "WORKER_USER_ANSWER_RECEIVED", json!({}))?;
        assert!(return_to_coordinator_tx(db, "t", "worker_failed")?);
        Ok(())
    })
    .unwrap();
    for i in 0..3 {
        s.write(|db| {
            propose_replan_tx(
                db,
                "t",
                "runtime",
                &format!("replan-{i}"),
                "replan_request",
                &json!({"reason":"different decomposition"}),
            )
        })
        .unwrap();
    }
    // Ordinary replan requests remain replan requests across revisions.
    assert_eq!(
        s.write(|db| propose_replan_tx(
            db,
            "t",
            "runtime",
            "exhausted",
            "replan_request",
            &json!({})
        ))
        .unwrap()["decision"],
        "replan"
    );
}

#[test]
fn redundant_replan_after_confirmed_coordinator_continuation_is_refused() {
    let project = Project::new();
    let s = project.open();
    let machine = TaskMachine::new(&s);
    let owner = machine.create("t", "goal", "owner").unwrap();
    machine
        .transition(
            "t",
            &owner,
            "start",
            TaskState::Planning,
            None,
            &FoundationGuards,
        )
        .unwrap();
    s.write(|db| {
        propose_replan_tx(
            db,
            "t",
            "runtime",
            "first",
            "replan_request",
            &json!({"reason":"change approach"}),
        )?;
        settle_recovery_tx(db, "t", TaskState::Planning)?;
        event_tx(
            db,
            "t",
            "NATIVE_COORDINATOR_CONTINUED",
            json!({"state":"PLANNING"}),
        )?;
        let error = propose_replan_tx(
            db,
            "t",
            "runtime",
            "duplicate",
            "replan_request",
            &json!({"reason":"repeat"}),
        )
        .unwrap_err();
        assert_eq!(error.code(), "replan_already_pending");
        Ok(())
    })
    .unwrap();
}

#[test]
fn redundant_replan_after_recovery_returns_to_planning_is_refused() {
    let project = Project::new();
    let s = project.open();
    let machine = TaskMachine::new(&s);
    let owner = machine.create("t", "goal", "owner").unwrap();
    machine
        .transition(
            "t",
            &owner,
            "start",
            TaskState::Planning,
            None,
            &FoundationGuards,
        )
        .unwrap();
    s.write(|db| {
        // A plan exists, but no worker has claimed its first step.
        let initial = with_goal(&json!({"tasks":[{"id":"base","role":"general",
            "scope":["src"],"dependencies":[],"objective":"Implement the feature"}],
            "verification":[["cargo","test"]]}));
        plan::accept_tx(db, "t", "runtime", "plan", &initial)?;
        execution_baseline_tx(db, "t", &evidence('a'))?;
        propose_replan_tx(
            db,
            "t",
            "runtime",
            "first",
            "replan_request",
            &json!({"reason":"change approach"}),
        )?;
        settle_recovery_tx(db, "t", TaskState::Planning)?;
        event_tx(
            db,
            "t",
            "NATIVE_COORDINATOR_CONTINUED",
            json!({"state":"PLANNING"}),
        )?;
        let error = propose_replan_tx(
            db,
            "t",
            "runtime",
            "duplicate",
            "replan_request",
            &json!({"reason":"repeat"}),
        )
        .unwrap_err();
        assert_eq!(error.code(), "replan_already_pending");
        Ok(())
    })
    .unwrap();
}
// Mirrors tests/test_runtime_task_machine.py::test_plan_atomic_and_idempotent,\n// additionally exercising stale task owner fencing through the writer executor.
#[test]
fn executor_commits_request_state_outbox_once_and_rejects_stale_owner() {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "o").unwrap();
    drop(s);
    let executor = StoreExecutor::open(p.key()).unwrap();
    let submit_cancel = |owner: OwnerEpoch| {
        submit(
            &executor,
            RuntimeRequest {
                task: "t".into(),
                owner,
                key: "cancel".into(),
                action: RuntimeAction::Cancel {
                    reason: "owner".into(),
                },
                evidence: EvidenceSnapshot::default(),
            },
        )
        .unwrap()
        .blocking_recv()
        .unwrap()
    };
    let first = submit_cancel(o.clone()).unwrap();
    assert_eq!(first, submit_cancel(o.clone()).unwrap());
    executor
        .write(move |db| {
            ownership::acquire_tx(db, "t", "replacement", Some(o.epoch))?;
            Ok(())
        })
        .unwrap()
        .blocking_recv()
        .unwrap()
        .unwrap();
    assert_eq!(
        submit_cancel(OwnerEpoch {
            owner: "o".into(),
            epoch: 1
        })
        .unwrap_err()
        .code(),
        "stale_owner"
    );
    assert_eq!(
        executor
            .read(|db| Ok(
                db.query_row("SELECT count(*) FROM runtime_requests", [], |r| r
                    .get::<_, i64>(0))?
            ))
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap(),
        1
    );
}
// Mirrors tests/test_runtime_task_machine.py::test_plan_atomic_and_idempotent (rollback invariant).
#[test]
fn event_failure_rolls_back_stop_and_questions() {
    let (_p, s, _) = setup();
    let before = count(&s, "runtime_events");
    s.write(|db|{db.execute_batch("CREATE TRIGGER fail_stop BEFORE INSERT ON runtime_events BEGIN SELECT RAISE(ABORT,'fault'); END;")?;Ok(())}).unwrap();
    assert!(s
        .write(|db| stop_tx(db, "t", "coordinator_failed"))
        .is_err());
    assert_eq!(state(&s), "EXECUTING");
    assert_eq!(count(&s, "pending_questions"), 0);
    assert_eq!(count(&s, "runtime_events"), before);
}
// Mirrors tests/test_workspace_pause_service.py::test_resume_uses_the_version_shown_after_stop
// and tests/test_workspace_outbox.py transactional invalidation behavior.
#[test]
fn bound_pause_version_outbox_and_receipt_share_one_commit() {
    let (_p, s, o) = setup();
    s.write(|db|{
        db.execute("INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1)",[])?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES ('task','p','description','now')",[])?;
        db.execute("INSERT INTO workspace_executions VALUES ('execution','task','t','session',1,1,'now')",[])?;
        Ok(())
    }).unwrap();
    let old = s.write(|db| pause_version_tx(db, "t")).unwrap();
    s.write(|db| owner_pause_tx(db, "t", &o, "pause", false, old))
        .unwrap();
    let version = s.write(|db| pause_version_tx(db, "t")).unwrap();
    assert!(version > old);
    let outbox = count(&s, "workspace_outbox");
    assert!(outbox > 0);
    s.write(|db| owner_pause_tx(db, "t", &o, "pause", false, old))
        .unwrap();
    assert_eq!(count(&s, "workspace_outbox"), outbox);
    assert_eq!(
        s.write(|db| owner_pause_tx(db, "t", &o, "stale", true, old))
            .unwrap_err()
            .code(),
        "stale_version"
    );
    let before_requests = count(&s, "runtime_requests");
    let before_events = count(&s, "runtime_events");
    s.write(|db|{db.execute_batch("CREATE TEMP TRIGGER reject_outbox BEFORE INSERT ON workspace_outbox BEGIN SELECT RAISE(ABORT,'outbox fault'); END;")?;Ok(())}).unwrap();
    assert!(s
        .write(|db| owner_pause_tx(db, "t", &o, "resume", true, version))
        .is_err());
    assert_eq!(state(&s), "PAUSED");
    assert_eq!(count(&s, "workspace_outbox"), outbox);
    assert_eq!(count(&s, "runtime_requests"), before_requests);
    assert_eq!(count(&s, "runtime_events"), before_events);
}
// Mirrors tests/test_review_revision_rebind.py::test_a_changed_project_rebinds_the_review_and_a_new_submission_succeeds.
#[test]
fn review_rebinding_refusal_is_durable_and_new_key_can_succeed() {
    let (_p, s, o) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        add_review_tx(db, "t", &e)?;
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &e)
    })
    .unwrap();
    e.project_digest = Some("c".repeat(64));
    e.artifacts.insert("review".into(), "d".repeat(64));
    s.write(|db| publish(db, "ar", "review")).unwrap();
    let request = |key: &str, e: EvidenceSnapshot| RuntimeRequest {
        task: "t".into(),
        owner: o.clone(),
        key: key.into(),
        action: RuntimeAction::RecordResult {
            assignment: "ar".into(),
            result: json!({"report_ref":"review","summary":"Approved","checks":[],"verdict":"APPROVE"}),
        },
        evidence: e,
    };
    // Snapshot is constructed afresh, not cloned out of any model payload.
    let mut changed = evidence('c');
    changed.artifacts.insert("review".into(), "d".repeat(64));
    let r = s
        .write(|db| execute_tx(db, &request("old", changed)))
        .unwrap();
    assert_eq!(r["error"], "review_project_revision_changed");
    let r = s
        .write(|db| execute_tx(db, &request("old", evidence('c'))))
        .unwrap();
    assert_eq!(r["error"], "review_project_revision_changed");
    s.write(|db| execute_tx(db, &request("new", e))).unwrap();
    s.write(|db| cortex_core::lifecycle::review::advance_tx(db, "t"))
        .unwrap();
    assert_eq!(state(&s), "VERIFYING");
}
// Mirrors tests/test_review_revision_rebind.py::test_a_project_that_keeps_changing_is_refused_after_the_bound.
#[test]
fn changing_review_has_three_rebinds_not_an_infinite_loop() {
    let (_p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        add_review_tx(db, "t", &e)?;
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &e)
    })
    .unwrap();
    for (i, c) in ['c', 'd', 'e', 'f'].into_iter().enumerate() {
        let refusal = s
            .write(|db| {
                cortex_core::lifecycle::review::preflight_result_tx(
                    db,
                    "t",
                    "ar",
                    &format!("key-{i}"),
                    &evidence(c),
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            refusal["error"],
            if i < 3 {
                "review_project_revision_changed"
            } else {
                "review_project_revision_unstable"
            }
        );
    }
    assert_eq!(
        s.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='REVIEW_STARTED'",
            [],
            |r| r.get::<_, i64>(0)
        )?))
        .unwrap(),
        4
    );
}
/// Owner store 2026-11-19: after three rebinds a review was refused
/// `review_project_revision_unstable` six times and the task went to recovery,
/// because no binding was recorded past the budget and every later submission was
/// compared with the stale one. Once two submissions see the same project, the
/// review is re-bound and the next submission on that state is accepted.
#[test]
fn an_unstable_review_rebinds_once_the_project_is_stable_again() {
    let (_p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        add_review_tx(db, "t", &e)?;
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &e)
    })
    .unwrap();
    let submit = |key: &str, c: char| {
        s.write(|db| {
            cortex_core::lifecycle::review::preflight_result_tx(db, "t", "ar", key, &evidence(c))
        })
        .unwrap()
        .map(|r| r["error"].as_str().unwrap().to_owned())
    };
    for (i, c) in ['c', 'd', 'e'].into_iter().enumerate() {
        assert_eq!(
            submit(&format!("k{i}"), c).as_deref(),
            Some("review_project_revision_changed")
        );
    }
    // Still changing: unstable, and the stale binding stays.
    assert_eq!(
        submit("k3", 'f').as_deref(),
        Some("review_project_revision_unstable")
    );
    assert_eq!(
        submit("k4", 'g').as_deref(),
        Some("review_project_revision_unstable")
    );
    // A key refused as unstable never records a verdict.
    assert_eq!(
        submit("k4", 'g').as_deref(),
        Some("review_resubmit_required")
    );
    // Unchanged since the previous refusal: re-bound to that state.
    assert_eq!(
        submit("k5", 'g').as_deref(),
        Some("review_project_revision_changed")
    );
    let latest: Value = serde_json::from_str(
        &s.read(|db| Ok(db.query_row(
            "SELECT payload_json FROM runtime_events WHERE type='REVIEW_STARTED' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get::<_, String>(0)
        )?))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(latest["revision_digest"], "g".repeat(64));
    assert_eq!(latest["after_unstable"], true);
    // The next submission on the same state passes the preflight.
    assert_eq!(submit("k6", 'g'), None);
}
/// Older parity fixtures seed execution rows directly. Supply their missing
/// planned owners and settle the fixture processes before coordinator admission.
fn settle_review_fixture(db: &Transaction<'_>) -> CoreResult<()> {
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE task_id='t'",
        [],
    )?;
    db.execute("UPDATE runtime_tasks SET plan_json=json_set(plan_json,'$.tasks',json((
        SELECT json_group_array(json_patch(json_object('id',node_id,'role',role,'scope',json(scope_json)),
            coalesce(json_extract(runtime_tasks.plan_json,'$.routing.'||node_id),'{}')))
        FROM runtime_nodes WHERE task_id='t' AND revision=1 AND stage='execution')))
        WHERE task_id='t' AND json_type(plan_json,'$.tasks') IS NULL", [])?;
    assert!(db.query_row("SELECT json_type(plan_json,'$.tasks')='array' AND json_array_length(plan_json,'$.tasks')>0 FROM runtime_tasks WHERE task_id='t'",[],|row|row.get::<_,bool>(0))?);
    Ok(())
}

// Mirrors tests/test_targeted_review_fixes.py::test_a_local_finding_creates_a_single_fix_with_only_its_findings.
#[test]
fn targeted_review_fix_retains_effective_scope_and_only_local_findings() {
    let (_p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db|{
        for node in ["force_cancel_runs", "clone"] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',0,?,'worker-general','Previous branch','[]','[\"extra\"]','execution','completed',NULL,NULL)", [node])?;
        }
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'other','worker-general','Other branch','[]','[\"docs\"]','execution','completed',NULL,NULL)", [])?;
        event_tx(db,"t","ACCESS_GRANTED",json!({"assignment_ref":"a","added_paths":["extra"]}))?;
        add_review_tx(db,"t",&e)?;
        db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
            [json!({"verdict":"INCOMPLETE","summary":"shared summary","report_ref":"review",
                "not_covered":[{"item":"Docker cleanup","blocker":"tool_unavailable","reason":"Docker was unavailable"}],
                "findings":[
                {"node":"force_cancel_runs","cross_cutting":false,"files":["extra/file.rs"],"fix":"Check the empty value"},
                {"node":"clone","cross_cutting":false,"files":["extra/sibling.rs"],"fix":"Clean up the clone"}]}).to_string()])?;
        settle_review_fixture(db)?;
        cortex_core::lifecycle::review::advance_tx(db,"t")?;
        support::authorize_review_repair(db, "t")?;
        let (scope,objective):(String,String)=db.query_row("SELECT scope_json,objective FROM runtime_nodes WHERE node_id='_fix_1_n'",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        assert!(scope.contains("extra"));assert!(objective.contains("Check the empty value"));assert!(!objective.contains("shared summary"));
        assert!(objective.contains("review report: review"));
        assert!(objective.contains("identify the cause"));
        assert!(objective.contains("nearby files in your assigned scope that use the same mechanism"));
        assert!(objective.contains("list every changed project-relative path"));
        let count: i64 = db.query_row("SELECT count(*) FROM runtime_nodes WHERE revision=1 AND node_id LIKE '_fix_%'", [], |r| r.get(0))?;
        assert_eq!(count, 1);
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_fix_1_n'",
            [json!({"report_ref":"repair-report","summary":"Fixed both cleanup paths"}).to_string()],
        )?;
        for path in ["extra/file.rs", "extra/sibling.rs"] {
            event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":path,"operation":"modified"}))?;
        }
        add_review_tx(db, "t", &evidence('c'))?;
        assert_eq!(db.query_row("SELECT revision FROM runtime_tasks WHERE task_id='t'", [], |r| r.get::<_,i64>(0))?, 1);
        let next_role: String = db.query_row(
            "SELECT role FROM runtime_nodes WHERE node_id='_review_2'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(next_role, "worker-code-reviewer");
        let packet = cortex_core::lifecycle::reconciliation::review_packet_tx(db, "t", "_review_2", None, None, &Default::default())?;
        assert_eq!(packet["previous_review"]["findings"][0]["node"], "force_cancel_runs");
        assert_eq!(packet["previous_review"]["finding_routes"][0]["source_revision"], 0);
        assert_eq!(packet["previous_review"]["finding_routes"][0]["current_plan_nodes"], json!(["n"]));
        assert_eq!(packet["previous_review"]["scheduled_routes"][0]["repair_nodes"], json!(["_fix_1_n"]));
        db.execute("UPDATE runtime_tasks SET revision=2,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"replacement"}]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',2,'replacement','worker-general','New branch','[]','[\"extra\"]','execution','completed',NULL,NULL)", [])?;
        let replanned = cortex_core::lifecycle::reconciliation::review_packet_tx(db, "t", "_review_1", None, None, &Default::default())?;
        for (index, node) in ["force_cancel_runs", "clone"].into_iter().enumerate() {
            assert_eq!(replanned["previous_review"]["findings"][index]["node"], node);
            assert_eq!(replanned["previous_review"]["finding_routes"][index]["source_revision"], 0);
            assert_eq!(replanned["previous_review"]["finding_routes"][index]["current_plan_nodes"], json!(["replacement"]));
            assert_eq!(replanned["previous_review"]["scheduled_routes"][index]["repair_nodes"], json!(["_fix_1_n"]));
        }
        assert_eq!(replanned["finding_references"], json!(["clone","force_cancel_runs","replacement"]));
        assert_eq!(replanned["evidence_finding_targets"],json!({}));
        db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND revision=0 AND node_id='force_cancel_runs'",[json!({"report_ref":"prior-report"}).to_string()])?;
        db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND revision=2 AND node_id='replacement'",[json!({"report_ref":"current-report"}).to_string()])?;
        let current=cortex_core::lifecycle::reconciliation::review_packet_tx(db,"t","_review_1",None,None,&Default::default())?;
        assert_eq!(current["evidence_finding_targets"],json!({"replacement":"current-report"}));
        assert_eq!(packet["previous_review"]["not_covered"][0]["item"], "Docker cleanup");
        for path in ["extra/file.rs", "extra/sibling.rs"] {
            assert!(packet["changed_files"]["files"].as_array().unwrap().iter()
                .any(|file| file["path"] == path && file["required"] == true));
        }
        Ok(())
    }).unwrap();
    assert_eq!(state(&s), "REVIEWING");
}

#[test]
fn failed_review_diagnostic_stays_failed_until_coordinator_recovery() {
    use cortex_core::{
        lifecycle::{automatic, execution},
        scheduler,
    };

    let (_p, store, owner) = setup();
    let mut snapshot = evidence('b');
    finish_execution(&store, &mut snapshot);
    store.write(|db| {
        settle_fixture_attempt(db, "xa", "c")?;
        add_review_tx(db, "t", &snapshot)?;
        bind(db, "_review_1", "ar", "review-attempt", "review-channel")?;
        start_review_tx(db, "t", "ar", &snapshot)?;
        event_tx(db, "t", "REVIEW_PACKET", json!({
            "assignment_ref":"ar","packet":{"changed_files":{"files":[{"path":"src/policy","required":true}]}}
        }))?;
        let digest = "b".repeat(64);
        let diagnostic = json!({
            "tool_call_ref":"search","revision_digest":digest,"profile":"read_only",
            "argv":["rg","-n","pattern","src","missing-input"],"exit_code":2,
            "complete":true,"settled":true,"output_truncated":false,"failure":null,
            "output":"rg: missing-input: No such file or directory (os error 2)"
        });
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t','search-key','review-channel','command_run','k',?)",
            [diagnostic.to_string()],
        )?;
        let failed = json!({
            "verdict":"INCOMPLETE","assignment_outcome":"failed","project_digest":digest,"review_digest":digest,
            "blocker":{"kind":"tool_unavailable","detail":"The diagnostic search could not finish."},
            "not_covered":[{"item":"Diagnostic search","blocker":"tool_unavailable","reason":"Missing search input"}],
            "checks":[{"outcome":"failed","evidence_strength":"verified","tool_call_ref":"search"}]
        }).to_string();
        db.execute("UPDATE runtime_nodes SET status='failed',result_json=? WHERE node_id='_review_1'", [&failed])?;
        let advance = || {
            execution::advance_tx(
                &store, db, "t", &owner, &scheduler::policy::NativePolicy::default(),
                scheduler::retry::RetryWindow::default,
                execution::Observation {
                    state: TaskState::Reviewing, revision: 1, checkout_wait: false, checkout_busy: false,
                    defer_read_only: false, write_baseline: false, observe_execution: false,
                    failed_through: 0, e: &snapshot, baseline_manifest: None,
                },
            )
        };
        advance()?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Reviewing, 1));
        assert!(automatic::deferred_technical_stop(db, "t")?);
        assert!(automatic::owed(db, "t")?.is_none());
        settle_fixture_attempt(db, "review-attempt", "review-channel")?;
        advance()?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Recovering, 1));
        let pending = automatic::owed(db, "t")?.expect("review failure needs a coordinator decision");
        assert_eq!(pending.evidence["reason"], "review_blocked");
        assert_eq!(pending.evidence["strategy_owner"], "coordinator");
        assert_eq!(pending.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_none());
        let review: (String, String, String) = db.query_row(
            "SELECT status,assignment_ref,result_json FROM runtime_nodes WHERE node_id='_review_1'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(review, ("failed".into(), "ar".into(), failed));
        let producer: (String, String) = db.query_row(
            "SELECT status,assignment_ref FROM runtime_nodes WHERE node_id='n'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(producer, ("completed".into(), "a".into()));
        let recorded: String = db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id='t' AND actor='review-channel' AND request_key='search-key'",
            [], |r| r.get(0),
        )?;
        assert_eq!(serde_json::from_str::<Value>(&recorded)?, diagnostic);
        Ok(())
    }).unwrap();
}

#[test]
fn cross_cutting_review_finding_schedules_only_the_affected_branches() {
    use cortex_core::lifecycle::{automatic, domain};

    let (_p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'b','worker-backend-dev','Docs branch','[]','[\"docs\"]','execution','completed',NULL,'{}')",
            [],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'c','worker-backend-dev','Unrelated branch','[]','[\"tests\"]','execution','completed',NULL,'{}')",
            [],
        )?;
        add_review_tx(db, "t", &e)?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
            [json!({"verdict":"REQUEST_CHANGES","summary":"shared contract","report_ref":"review","findings":[
                {"node":"n","cross_cutting":true,"files":["src/lib.rs","docs/api.md"],"fix":"Keep implementation and docs aligned"}
            ]}).to_string()],
        )?;
        settle_review_fixture(db)?;
        cortex_core::lifecycle::review::advance_tx(db, "t")?;
        let pending = automatic::owed(db, "t")?.expect("cross-cutting review decision");
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_none());
        let repair_count = || db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND node_id GLOB '_fix_*'",
            [],
            |r| r.get::<_, i64>(0),
        );
        assert_eq!(repair_count()?, 0);

        db.execute_batch("SAVEPOINT alternative_repair")?;
        support::coordinator_selects_strategy(
            db, "t", "repair",
            "Plan one shared contract check covering the implementation and documentation together.",
        )?;
        let chosen = automatic::owed(db, "t")?.expect("coordinator's repair strategy");
        automatic::resume_tx(db, "t", chosen.event)?.expect("return to planning");
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        assert_eq!(repair_count()?, 0);
        db.execute_batch("ROLLBACK TO alternative_repair; RELEASE alternative_repair")?;

        let packet = support::authorize_review_repair(db, "t")?;
        assert_eq!(packet["review"], "_review_1");
        assert_eq!(packet["report_ref"], "review");
        assert_eq!(packet["findings"][0]["fix"], "Keep implementation and docs aligned");
        assert_eq!(packet["assignments"], json!([
            {"node":"b","files":["docs/api.md"]}, {"node":"n","files":["src/lib.rs"]}
        ]));
        Ok(())
    }).unwrap();
    let fixes: Vec<String> = s.read(|db| Ok(db.prepare(
        "SELECT node_id FROM runtime_nodes WHERE task_id='t' AND node_id LIKE '_fix_%' ORDER BY node_id"
    )?.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?)).unwrap();
    assert_eq!(fixes, vec!["_fix_1_b", "_fix_1_n"]);
    assert_eq!(state(&s), "EXECUTING");
}

#[test]
fn a_finding_naming_a_sibling_file_is_split_to_the_branch_that_owns_each_file() {
    for cross_cutting in [true, false] {
        let (_p, s, _) = setup();
        let mut e = evidence('b');
        finish_execution(&s, &mut e);
        s.write(|db| {
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,'b','worker-backend-dev','Docs branch','[]','[\"docs\"]','execution','completed',NULL,'{}')",
                [],
            )?;
            add_review_tx(db, "t", &e)?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
                [json!({"verdict":"REQUEST_CHANGES","summary":"shared contract","report_ref":"review","findings":[
                    {"node":"n","cross_cutting":cross_cutting,"files":["src/lib.rs","docs/api.md"],
                        "fix":"Keep the preset and its documentation aligned"}
                ]}).to_string()],
            )?;
            settle_review_fixture(db)?;
            cortex_core::lifecycle::review::advance_tx(db, "t")?;
            support::authorize_review_repair(db, "t")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(state(&s), "EXECUTING", "{cross_cutting}");
        let objective = |node: &str| -> String {
            s.read(|db| {
                Ok(db.query_row(
                    "SELECT objective FROM runtime_nodes WHERE task_id='t' AND node_id=?",
                    [node],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        // Each repair edits only the file its branch owns and names the sibling repair
        // for the other one, so neither needs access to a file the other holds.
        let own = objective("_fix_1_n");
        assert!(own.contains("- Files: src/lib.rs\n"), "{own}");
        assert!(own.contains("docs/api.md (repair _fix_1_b)"), "{own}");
        let sibling = objective("_fix_1_b");
        assert!(sibling.contains("- Files: docs/api.md\n"), "{sibling}");
        assert!(
            sibling.contains("src/lib.rs (repair _fix_1_n)"),
            "{sibling}"
        );
        let requested = latest_payload(&s, "REVIEW_CHANGES_REQUESTED");
        assert_eq!(requested["targeted"], true, "{cross_cutting}");
        let mut fixes = requested["fixes"].as_array().unwrap().clone();
        fixes.sort_by_key(|fix| fix.to_string());
        assert_eq!(fixes, vec![json!("_fix_1_b"), json!("_fix_1_n")]);
        let routes = requested["finding_routes"].as_array().unwrap();
        assert_eq!(routes[0]["current_plan_nodes"], json!(["b", "n"]));
        assert_eq!(routes[0]["repair_nodes"], json!(["_fix_1_b", "_fix_1_n"]));
        let returned: i64 = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='RETURNED_TO_COORDINATOR'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(returned, 0, "{cross_cutting}");
    }
}

#[test]
fn historical_repair_for_replan_requires_local_evidence_and_respects_current_owners() {
    let (_p, store, _) = setup();
    TaskMachine::new(&store)
        .create("peer", "Document the same project", "owner")
        .unwrap();
    let mut e = evidence('b');
    finish_execution(&store, &mut e);
    let path = "docs/guide.md";
    let finding = json!({"node":"old_docs","type":"repair","files":[path],
        "fix":"Correct the guide","cross_cutting":false});
    store.write(|db| {
        // Both tasks have a completed node with the same name, revision, path and bytes.
        let receipt = |task: &str| -> CoreResult<Value> {
            let channel = format!("{task}-channel");
            let assignment = format!("{task}-prior");
            db.execute("INSERT INTO runtime_nodes VALUES (?,0,'old_docs','worker-general','Docs','[]','[\"docs\"]','execution','completed',?,'{}')",
                (task, &assignment))?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,owner_epoch,issued_at)
                VALUES (?,'fixture',?,'thread','worker',?,1,'now')", (&channel, task, &assignment))?;
            let write = event_tx(db, task, "NATIVE_PROJECT_WRITTEN",
                json!({"channel_id":channel,"path":path,"sha256":"a".repeat(64)}))?;
            Ok(json!({"path":path,"required":true,"provenance":"write_receipt",
                "current_sha256":"a".repeat(64),"last_write":{"node":"old_docs","revision":0,
                "event_id":write,"matches_current":true,"sha256":"a".repeat(64)}}))
        };
        let local = receipt("t")?;
        let foreign = receipt("peer")?;
        add_review_tx(db, "t", &e)?;
        db.execute("UPDATE runtime_nodes SET assignment_ref='review',status='running' WHERE task_id='t' AND node_id='_review_1'", [])?;
        let validate = |files: Value| {
            event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"review","node":"_review_1","packet":{
                "finding_references":["old_docs"],"changed_files":{"files":files}}}))?;
            review::finding_scope_errors(db, "t", "review", std::slice::from_ref(&finding), true)
        };
        // Exactly one valid join is insufficient when the packet repeats the path.
        for files in [json!([foreign]), json!([local,foreign]), json!([foreign,local])] {
            let errors = validate(files)?;
            assert!(errors.references.is_empty());
            assert_eq!(errors.files.len(), 1);
            assert!(errors.files[0].contains("no current repair node"));
        }
        let unowned = validate(json!([local]))?;
        assert!(unowned.files.is_empty() && unowned.references.is_empty());
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'docs','worker-general','Docs','[]','[\"docs\"]','execution','completed',NULL,'{}')", [])?;
        db.execute_batch("SAVEPOINT overlapping_owner")?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'guide','worker-general','Guide','[]','[\"docs/guide.md\"]','execution','completed',NULL,'{}')", [])?;
        let ambiguous = validate(json!([local]))?;
        assert!(ambiguous.references.is_empty());
        assert_eq!(ambiguous.files.len(), 1);
        assert!(ambiguous.files[0].contains("matching current repair nodes: docs, guide"));
        db.execute_batch("ROLLBACK TO overlapping_owner; RELEASE overlapping_owner")?;
        let unique = validate(json!([local]))?;
        assert!(unique.files.is_empty() && unique.references.is_empty());
        db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id='t' AND node_id='_review_1'",
            [json!({"verdict":"REQUEST_CHANGES","report_ref":"review-report","summary":"Correct the guide","findings":[finding]}).to_string()])?;
        settle_review_fixture(db)?;
        review::advance_tx(db, "t")?;
        support::authorize_review_repair(db, "t")?;
        Ok(())
    }).unwrap();
    assert_eq!(state(&store), "EXECUTING");
    let requested = latest_payload(&store, "REVIEW_CHANGES_REQUESTED");
    assert_eq!(requested["targeted"], true);
    assert_eq!(requested["fixes"], json!(["_fix_1_docs"]));
}

#[test]
fn historical_repair_for_replan_preserves_the_first_submission() {
    check_historical_repair_for_replan(false);
}

#[test]
fn historical_repair_for_replan_survives_a_different_representative_slice() {
    check_historical_repair_for_replan(true);
}

fn check_historical_repair_for_replan(parallel: bool) {
    for exhausted in [false, true] {
        let (_p, s, _) = setup();
        let mut e = evidence('b');
        finish_execution(&s, &mut e);
        let path = "docs/guide.md";
        let finding = json!({"node":"old_docs","type":"repair","files":[path],
            "fix":"Correct the guide","cross_cutting":false});
        s.write(|db| {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',0,'old_docs','worker-general','Docs','[]','[\"docs\"]','execution','completed','prior','{}')", [])?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,owner_epoch,issued_at)
                VALUES ('prior-channel','fixture','t','thread','worker','prior',1,'now')", [])?;
            let write = event_tx(db, "t", "NATIVE_PROJECT_WRITTEN",
                json!({"channel_id":"prior-channel","path":path,"sha256":"a".repeat(64)}))?;
            add_review_tx(db, "t", &e)?;
            db.execute("UPDATE runtime_nodes SET assignment_ref='review',status='running' WHERE task_id='t' AND node_id='_review_1'", [])?;
            let mut file = json!({"path":path,"required":true,"provenance":"write_receipt",
                "current_sha256":"b".repeat(64),"last_write":{"node":"old_docs","revision":0,
                "event_id":write,"matches_current":false,"sha256":"a".repeat(64)}});
            let packet = |files:Value| event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"review","node":"_review_1","packet":{
                "finding_references":["old_docs"],"changed_files":{"files":files}}}));
            let validate = |f:&Value| review::finding_scope_errors(db,"t","review",std::slice::from_ref(f),true);
            packet(json!([file,file]))?;
            assert_eq!(validate(&finding)?.files.len(),1);
            file["last_write"]["event_id"] = json!(0);
            packet(json!([file]))?;
            assert_eq!(validate(&finding)?.files.len(),1);
            file["last_write"]["event_id"] = json!(write);
            packet(json!([file]))?;
            let valid = validate(&finding)?;
            assert!(valid.references.is_empty() && valid.files.is_empty());
            for files in [json!(["docs/other.md"]),json!([path,"src/lib.rs"]),json!(["../unsafe"])] {
                let mut other = finding.clone();
                other["files"] = files;
                let errors = validate(&other)?;
                assert!(!errors.references.is_empty() || !errors.files.is_empty());
            }
            if exhausted {
                for _ in 0..MAX_COORDINATOR_RETURNS {
                    event_tx(db,"t","RETURNED_TO_COORDINATOR",json!({}))?;
                }
            }
            db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id='t' AND node_id='_review_1'",
                [json!({"verdict":"REQUEST_CHANGES","report_ref":"review-report","summary":"Correct the guide","findings":[finding]}).to_string()])?;
            if parallel {
                // Equal severity selects the later slice as representative. It
                // reviewed only src/lib.rs and cannot attest to the old write.
                let local = json!({"node":"n","type":"repair","files":["src/lib.rs"],
                    "fix":"Correct the implementation","cross_cutting":false});
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('t',1,'_review_2','worker-code-reviewer','Review','[]','[]','review','completed','second',?)",
                    [json!({"verdict":"REQUEST_CHANGES","report_ref":"second-report",
                        "summary":"Correct the implementation","findings":[local]}).to_string()],
                )?;
                for (index, node) in ["_review_1", "_review_2"].iter().enumerate() {
                    event_tx(db, "t", "REVIEW_RERUN", json!({
                        "revision":1,"rerun":node,"slice_group":"parallel",
                        "group_size":2,"group_index":index,"required_gap":250
                    }))?;
                }
                event_tx(db, "t", "REVIEW_PACKET", json!({
                    "assignment_ref":"second","node":"_review_2","packet":{
                        "finding_references":["n"],"changed_files":{"files":[
                            {"path":"src/lib.rs","required":true}
                        ]}
                    }
                }))?;
                let errors = review::finding_scope_errors(db,"t","second",&[local],true)?;
                assert!(errors.files.is_empty() && errors.references.is_empty());
            }
            review::advance_tx(db,"t")?;
            let fixes:i64=db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND node_id GLOB '_fix_*'",[],|r|r.get(0))?;
            assert_eq!(fixes,0);
            Ok(())
        }).unwrap();
        if parallel {
            let merged = latest_payload(&s, "REVIEW_SLICES_MERGED");
            assert_eq!(merged["review"], "_review_2");
            assert_eq!(merged["findings"], 2);
        }
        if !exhausted {
            assert_eq!(state(&s), "RECOVERING");
            let requested = latest_payload(&s, "REVIEW_CHANGES_REQUESTED");
            assert_eq!(requested["findings"][usize::from(parallel)], finding);
            assert_eq!(requested["unowned_files"], json!([path]));
            assert_eq!(requested["returned"], true);
        }
    }
}

/// Review findings at plan revision 1 against a node replanned away in revision 0
/// whose file no current branch owns. Returns the scheduled `_fix_` nodes.
fn review_with_orphaned_finding(cross_cutting: bool) -> (Project, Store, Vec<String>) {
    let (p, s, _) = setup();
    let mut e = evidence('b');
    finish_execution(&s, &mut e);
    s.write(|db| {
        // The replanned-away node of the previous revision.
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',0,'settings_panel','worker-frontend-dev','Panel','[]','[\"packages/ui\"]','execution','completed',NULL,'{}')",
            [],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'docs','worker-technical-writer','Docs branch','[]','[\"docs\"]','execution','completed',NULL,'{}')",
            [],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'web_smoke','worker-qa-engineer','Smoke branch','[]','[\"scripts\"]','execution','completed',NULL,'{}')",
            [],
        )?;
        add_review_tx(db, "t", &e)?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
            [json!({"verdict":"REQUEST_CHANGES","summary":"panel and docs","report_ref":"review","findings":[
                {"node":"docs","cross_cutting":false,"files":["docs/guide.md"],"fix":"Correct the guide"},
                {"node":"settings_panel","cross_cutting":cross_cutting,"files":["packages/ui/panel.css"],
                    "fix":"Let the comparison table scroll in the sheet"}
            ]}).to_string()],
        )?;
        cortex_core::lifecycle::review::advance_tx(db, "t")?;
        Ok(())
    })
    .unwrap();
    let fixes = s
        .read(|db| {
            Ok(db
                .prepare("SELECT node_id FROM runtime_nodes WHERE task_id='t' AND node_id LIKE '\\_fix\\_%' ESCAPE '\\' ORDER BY node_id")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    (p, s, fixes)
}

fn latest_payload(s: &Store, kind: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id DESC LIMIT 1",
            [kind],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}

#[test]
fn a_finding_no_current_branch_owns_goes_to_the_coordinator_not_every_branch() {
    for cross_cutting in [true, false] {
        let (_p, s, fixes) = review_with_orphaned_finding(cross_cutting);
        // No branch receives findings about files it does not own, the unrelated
        // smoke branch included.
        assert!(fixes.is_empty(), "{cross_cutting}: {fixes:?}");
        assert_eq!(state(&s), "RECOVERING", "{cross_cutting}");
        assert_eq!(
            latest_payload(&s, "RETURNED_TO_COORDINATOR")["reason"],
            "review_findings_unowned"
        );
        let requested = latest_payload(&s, "REVIEW_CHANGES_REQUESTED");
        assert_eq!(requested["returned"], true);
        assert_eq!(requested["targeted"], false);
        assert_eq!(requested["fixes"], json!([]));
        assert_eq!(
            requested["fallback"],
            if cross_cutting {
                "cross_cutting_unassigned"
            } else {
                "files_outside_scope"
            }
        );
        assert_eq!(requested["unowned_files"], json!(["packages/ui/panel.css"]));
        assert_eq!(requested["findings"].as_array().unwrap().len(), 2);
        let routes = requested["finding_routes"].as_array().unwrap();
        assert_eq!(routes[0]["current_plan_nodes"], json!(["docs"]));
        assert_eq!(routes[1]["source_node"], "settings_panel");
        assert_eq!(routes[1]["source_revision"], 0);
        assert_eq!(routes[1]["current_plan_nodes"], json!([]));
        // The coordinator's recovery context carries the complete findings.
        let context = s
            .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
            .unwrap()
            .to_string();
        assert!(context.contains("Let the comparison table scroll in the sheet"));
        assert!(context.contains("Correct the guide"));
    }
}
// Mirrors tests/test_worker_wait_continuation.py::test_complete_batch_resumes_same_worker_session_without_blocking_sibling.
#[test]
fn sessionless_worker_question_is_rejected_without_pausing_siblings() {
    for session in [None, Some("")] {
        let (_p, s, _) = setup();
        s.write(|db| {
            db.execute(
                "UPDATE delegation_provisioning SET engine_session_ref=? WHERE channel_id='c'",
                [session],
            )?;
            Ok(())
        })
        .unwrap();
        let error = s
            .write(|db| {
                request_tx_bound(
                    db,
                    "t",
                    "c",
                    "unbound",
                    &[QuestionForm {
                        question: "Choose?".into(),
                        description: None,
                        options: vec!["A".into(), "B".into()],
                    }],
                )
            })
            .unwrap_err();
        assert_eq!(error.code(), "worker_question_session_required");
        s.write(|db| {
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Executing);
            assert!(projection_tx(db, "t")?.is_empty());
            let events: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='USER_QUESTION_REQUESTED'", [], |r| r.get(0))?;
            assert_eq!(events, 0);
            assert!(check_mutation_tx(db, "t", "sibling").is_ok());
            Ok(())
        }).unwrap();
    }
}

#[test]
fn complete_question_batch_readies_one_continuation_without_blocking_siblings() {
    let (_p, s, _) = setup();
    let q = s
        .write(|db| {
            request_tx_bound(
                db,
                "t",
                "c",
                "batch",
                &[
                    QuestionForm {
                        question: "First?".into(),
                        description: None,
                        options: vec!["A".into(), "B".into()],
                    },
                    QuestionForm {
                        question: "Second?".into(),
                        description: None,
                        options: vec!["C".into(), "D".into()],
                    },
                ],
            )
        })
        .unwrap();
    s.write(|db| {
        answer_tx(
            db,
            "t",
            q["questions"][0]["question_id"].as_str().unwrap(),
            "A",
            "text",
            None,
        )?;
        assert_eq!(projection_tx(db, "t")?[0]["status"], "open");
        assert!(check_mutation_tx(db, "t", "sibling").is_ok());
        answer_tx(
            db,
            "t",
            q["questions"][1]["question_id"].as_str().unwrap(),
            "D",
            "elicitation",
            None,
        )?;
        let claim = claim_tx(db, "t", "a", "es-xa")?.unwrap();
        assert_eq!(claim["answer"].as_array().unwrap().len(), 2);
        assert!(claim_tx(db, "t", "a", "es-xa")?.is_none());
        Ok(())
    })
    .unwrap();
}
// Mirrors tests/test_recovery_cancellation_targets.py::test_a_stop_recorded_before_captures_existed_is_still_cancelled.
#[test]
fn recovery_backfills_legacy_cancelled_nodes_without_repeating_settled_ones() {
    let (_p, s, _) = setup();
    s.write(|db|{
        db.execute("UPDATE runtime_nodes SET status='cancelled'",[])?;
        db.execute("UPDATE runtime_tasks SET state='RECOVERING'",[])?;
        assert_eq!(recovery_cancellations_tx(db,"t")?.1,["a"]);
        assert_eq!(recovery_cancellations_tx(db,"t")?.1,["a"]);
        db.execute("INSERT INTO capacity_reservations VALUES ('cap','connection','t','a','xa','worker','released','now','now','process_exited')",[])?;
        settle_recovery_tx(db,"t",TaskState::Planning)?;
        assert!(recovery_cancellations_tx(db,"t")?.1.is_empty());Ok(())
    }).unwrap();
}
// Mirrors tests/test_lifecycle_integrity.py::test_every_path_that_cancels_a_worker_also_cancels_its_open_question.
#[test]
fn assignment_stop_closes_the_explicit_work_graph_attempt_not_the_engine_id() {
    let (_p, s, _) = setup();
    ask(&s);
    s.write(|db|{
        db.execute("INSERT INTO work_assignments VALUES ('work','t','n','{}',NULL,'running','structured','work-key','now')",[])?;
        db.execute("INSERT INTO work_assignment_attempts VALUES ('work-attempt','t','work',1,NULL,NULL,'{}','running',NULL,'attempt-key','now')",[])?;
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','delegation_requested','a','delegation',?,'runtime','now')",
            [json!({"work_attempt_ref":"work-attempt"}).to_string()])?;
        stop_assignment_tx(db,"t","a","owner_stop")?;
        assert_eq!(db.query_row("SELECT status FROM work_assignment_attempts WHERE attempt_id='work-attempt'",[],|r|r.get::<_,String>(0))?,"failed");
        assert_eq!(projection_tx(db,"t")?[0]["status"],"cancelled");Ok(())
    }).unwrap();
}
// Mirrors tests/test_runtime_task_machine.py::test_unrelated_same_name_pass_does_not_resolve_synthesis_gap.
#[test]
fn completion_never_infers_success_from_an_unverified_worker_check() {
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    finish_execution(&s, &mut e);
    s.write(|db| add_review_tx(db, "t", &e)).unwrap();
    verified(&s, &o, &e);
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    for outcome in ["passed", "not_run", "unverified"] {
        s.write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET result_json=? WHERE assignment_ref='a'",
                [
                    json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[
                        {"name":"missing receipt","outcome":outcome}
                    ]})
                    .to_string(),
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let code = s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code();
        assert_eq!(
            code,
            if outcome == "passed" {
                "completion_worker_check_unverified"
            } else {
                "completion_unresolved_worker_check"
            }
        );
    }
}

// Real store transactions, fake effect observations as in the existing completion
// fixtures. Completion rederives every link instead of trusting stored markers.
#[test]
fn resolved_check_history_is_rederived_at_completion() {
    use cortex_core::lifecycle::worker_checks;
    for kind in ["closed", "withdrawn", "retracted", "superseded"] {
        for invalid in ["valid", "forged_link", "lost_output", "later_failure"] {
            let (_p, s, o) = setup();
            let mut e = evidence('a');
            let bad_source = "import re; re.search('(', 'subject')";
            let good_source = "import re; re.search('subject', 'subject')";
            let output = "File \"<string>\"\nre.error: unbalanced pattern\n";
            let mut checks = vec![json!({"name":"check","outcome":"failed","tool_call_ref":"bad"})];
            if kind != "withdrawn" {
                checks.push(json!({"name":"check","outcome":"passed","tool_call_ref":"good"}));
            }
            match kind {
                "withdrawn" => checks[0]["probe_withdrawn"] = json!("expected exploratory error"),
                "retracted" => {
                    checks[0]["invocation_error"] =
                        json!({"corrected_by":"good","reason":"my regex typo"})
                }
                "superseded" => {
                    checks[0]["command_correction"] =
                        json!({"corrected_by":"good","reason":"my regex typo"})
                }
                _ => (),
            }
            s.write(|db| {
                for (reference,code,source) in [("bad",1,bad_source),("good",0,if kind=="closed" {bad_source} else {good_source})] {
                    let body=if code==1 {output} else {""};
                    let hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes()));
                    let receipt=json!({"tool_call_ref":reference,"argv":["python3","-B","-c",source],
                        "cwd":"/fixture","profile":"development","complete":true,"exit_code":code,
                        "failure":null,"revision_digest":"a".repeat(64),"large_output_id":reference,
                        "output":body,"byte_count":body.len()});
                    db.execute("INSERT INTO runtime_requests VALUES ('t',?,'c','command_run','bound',?)",(reference,receipt.to_string()))?;
                    db.execute("INSERT INTO large_outputs VALUES (?,'t','c','terminal',?,'fixture',?,0,?,NULL,NULL,'now')",
                        (reference,&hash,body.len() as i64,code))?;
                    e.artifacts.insert(reference.into(),hash);
                }
                Ok(())
            }).unwrap();
            let normalized = s
                .read(|db| {
                    let mut runs = worker_checks::load_runs(db, "t", "c")?;
                    worker_checks::observe_outputs(db, "t", &mut runs, &e.artifacts)?;
                    worker_checks::evaluate(&checks, &runs, e.project_digest.as_deref())
                })
                .unwrap();
            e.artifacts.insert("r".into(), "f".repeat(64));
            s.write(|db| {
                publish(db, "a", "r")?;
                record_result_tx(
                    db,
                    "t",
                    "a",
                    &json!({"report_ref":"r","summary":"done","checks":normalized}),
                    &e,
                )?;
                assert_eq!(
                    db.query_row(
                        "SELECT status FROM runtime_nodes WHERE assignment_ref='a'",
                        [],
                        |r| r.get::<_, String>(0)
                    )?,
                    "completed"
                );
                add_review_tx(db, "t", &e)?;
                Ok(())
            })
            .unwrap();
            verified(&s, &o, &e);
            e.workers
                .insert("xa".into(), ProcessObservation::ConfirmedExited);
            s.write(|db|{
                if invalid=="forged_link" {
                    let field=match kind {"closed"=>"closed_by","superseded"=>"superseded_by",_=>"retracted_by"};
                    db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,?, 'forged') WHERE assignment_ref='a'",
                        [format!("$.checks[0].{field}")])?;
                }
                if invalid=="later_failure" {
                    let raw:String=db.query_row("SELECT result_json FROM runtime_requests WHERE request_key='bad'",[],|r|r.get(0))?;
                    let mut receipt:Value=serde_json::from_str(&raw)?;
                    receipt["tool_call_ref"]=json!("late");
                    db.execute("INSERT INTO runtime_requests VALUES ('t','late','c','command_run','bound',?)",[receipt.to_string()])?;
                }
                Ok(())
            }).unwrap();
            if invalid == "lost_output" {
                e.artifacts.remove("bad");
            }
            let result = s.write(|db| complete_tx(db, "t", &e));
            // A withdrawn independent probe is not undone by another run; a
            // corrected invocation/exact rerun must still be current.
            let expected =
                invalid == "valid" || (invalid == "later_failure" && kind == "withdrawn");
            assert_eq!(result.is_ok(), expected, "{kind}/{invalid}: {result:?}");
        }
    }
}
#[test]
fn replacement_proposal_needs_bound_independent_review_and_full_final_verification() {
    for mode in [
        "accepted",
        "forged_pending",
        "unrelated_failure",
        "stale_checkout",
        "partial_verification",
        "dropped_verification_receipt",
        "wrong_report",
        "stale_decision",
    ] {
        let (_p, store, owner) = setup();
        let mut observed = evidence('a');
        observed.artifacts.insert("r".into(), "f".repeat(64));
        observed.artifacts.insert("review".into(), "e".repeat(64));
        for id in ["failed", "corrected", "unrelated"] {
            observed.artifacts.insert(id.into(), "b".repeat(64));
        }
        let proposal = json!({"criterion":"timing","corrected_by":"corrected","reason":"Use the production clock"});
        let mut checks = vec![
            json!({"name":"Original timing run","outcome":"failed","tool_call_ref":"failed",
                "replacement_proposal":proposal}),
            json!({"name":"Production clock run","outcome":"passed","tool_call_ref":"corrected"}),
        ];
        if mode == "forged_pending" {
            checks[0]
                .as_object_mut()
                .unwrap()
                .remove("replacement_proposal");
            checks[0]["replacement_review"] = json!({"status":"pending","criterion":"timing",
                "failed_receipt":"failed","corrected_receipt":"corrected"});
        }
        if mode == "unrelated_failure" {
            checks.push(
                json!({"name":"Another criterion","outcome":"failed","tool_call_ref":"unrelated"}),
            );
        }
        store.write(|db| {
            if mode == "partial_verification" {
                db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                    [json!({"verification":[["true"],["cargo","test"]]}).to_string()])?;
            }
            for (reference, code) in [("failed", 1), ("corrected", 0), ("unrelated", 1)] {
                let receipt = json!({"tool_call_ref":reference,"argv":["cargo","test","--test",reference],
                    "cwd":"/fixture","profile":"development","complete":true,"exit_code":code,
                    "failure":null,"revision_digest":"a".repeat(64),"large_output_id":reference,"byte_count":0});
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,'c','command_run','bound',?)",
                    (reference, receipt.to_string()))?;
                db.execute("INSERT INTO large_outputs VALUES (?,'t','c','terminal',?,'fixture',0,0,?,NULL,NULL,'now')",
                    (reference, "b".repeat(64), code))?;
            }
            publish(db, "a", "r")?;
            record_result_tx(db, "t", "a", &json!({"report_ref":"r","summary":"Timing verified","checks":checks}), &observed)?;
            let (status, raw): (String, String) = db.query_row(
                "SELECT status,result_json FROM runtime_nodes WHERE assignment_ref='a'",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let stored: Value = serde_json::from_str(&raw)?;
            assert_eq!(stored["checks"][0]["outcome"], "failed");
            if matches!(mode, "forged_pending" | "unrelated_failure") {
                assert_eq!(status, "failed");
                if mode == "forged_pending" {
                    assert!(stored["checks"][0]["replacement_review"].is_null());
                }
                return Ok(());
            }
            assert_eq!(status, "completed");
            assert_eq!(stored["checks"][0]["replacement_review"]["status"], "pending");
            // This checkout is identical to the baseline. The pending proposal
            // still requires a reviewer and cannot take the no-change waiver.
            add_review_tx(db, "t", &observed)?;
            assert_eq!(task_tx(db, "t")?.0, TaskState::Reviewing);
            bind(db, "_review_1", "ar", "xr", "cr")?;
            for (assignment, node, model) in [("a","n","worker-model"), ("ar","_review_1","review-model")] {
                event_tx(db, "t", "NATIVE_ROUTE_SELECTED", json!({
                    "assignment_ref":assignment,"node":node,"revision":1,"route_engine":"codex","model":model
                }))?;
            }
            start_review_tx(db, "t", "ar", &observed)?;
            publish(db, "ar", "review")?;
            let mut decision = json!({"report_ref":"review","summary":"Approved","verdict":"APPROVE","checks":[]});
            assert_eq!(record_result_tx(db, "t", "ar", &decision, &observed).unwrap_err().code(),
                "replacement_review_pending");
            decision["replacement_decisions"] = json!([{"criterion":"timing","failed_receipt":"failed",
                "corrected_receipt":"corrected","decision":"reject","reason":"The check is not equivalent"}]);
            assert_eq!(record_result_tx(db, "t", "ar", &decision, &observed).unwrap_err().code(),
                "replacement_review_rejected");
            decision["replacement_decisions"][0]["decision"] = json!("accept");
            decision["replacement_decisions"][0]["reason"] = json!("The corrected test covers the same timing assertions");
            record_result_tx(db, "t", "ar", &decision, &observed)?;
            cortex_core::lifecycle::review::advance_tx(db, "t")?;
            Ok(())
        }).unwrap();
        if matches!(mode, "forged_pending" | "unrelated_failure") {
            continue;
        }
        assert_eq!(state(&store), "VERIFYING", "{mode}");
        if mode == "partial_verification" {
            store
                .write(|db| {
                    retain_check_tx(
                        db,
                        "t",
                        &owner,
                        "check",
                        &["true".into()],
                        &CommandObservation {
                            complete: true,
                            exit_code: Some(0),
                            receipt_ref: "fixture:1".into(),
                        },
                        &observed,
                    )?;
                    assert!(!record_verification_tx(
                        db,
                        "t",
                        &["check".into()],
                        &observed
                    )?);
                    assert_eq!(
                        complete_tx(db, "t", &observed).unwrap_err().code(),
                        "completion_not_expected"
                    );
                    Ok(())
                })
                .unwrap();
            continue;
        }
        verified(&store, &owner, &observed);
        observed
            .workers
            .insert("xa".into(), ProcessObservation::ConfirmedExited);
        observed
            .workers
            .insert("xr".into(), ProcessObservation::ConfirmedExited);
        if mode == "stale_checkout" {
            observed.project_digest = Some("d".repeat(64));
        }
        if mode == "dropped_verification_receipt" {
            store.write(|db| {
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.checks',json('[]'))
                    WHERE task_id='t' AND type='VERIFICATION_PASSED'", [])?;
                Ok(())
            }).unwrap();
        }
        if mode == "wrong_report" {
            observed
                .artifacts
                .insert("different-report".into(), "c".repeat(64));
            store.write(|db| {
                db.execute("INSERT INTO reports VALUES ('different-report','t','report','different.md','now')", [])?;
                db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.report_ref','different-report','$.report_digest',?)
                    WHERE assignment_ref='a'", ["c".repeat(64)])?;
                Ok(())
            }).unwrap();
        }
        if mode == "stale_decision" {
            store.write(|db| {
                db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.replacement_decisions[0].revision',0)
                    WHERE assignment_ref='ar'", [])?;
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.result.replacement_decisions[0].revision',0)
                    WHERE task_id='t' AND type='WORKER_COMPLETED' AND json_extract(payload_json,'$.assignment_ref')='ar'", [])?;
                Ok(())
            }).unwrap();
        }
        let completion = store.write(|db| complete_tx(db, "t", &observed));
        match mode {
            "accepted" => {
                completion.unwrap();
                assert_eq!(state(&store), "COMPLETED");
            }
            "stale_checkout" | "wrong_report" | "stale_decision" => assert_eq!(
                completion.unwrap_err().code(),
                "completion_unresolved_worker_check"
            ),
            _ => assert_eq!(
                completion.unwrap_err().code(),
                "completion_verification_missing"
            ),
        }
    }
}

// A worker's `checks[].command` is descriptive: the cited receipt is the run. A verified
// pass whose description differs from the receipt's argv (an abbreviated inline script,
// as a live reviewer sent) completes after passing runtime verification; the receipt
// gates still apply, so a trivial receipt keeps completion refused whatever it says.
#[test]
fn descriptive_check_command_never_blocks_a_verified_pass_at_completion() {
    use cortex_core::lifecycle::worker_checks;
    let script = "import sys; sys.exit(0 if open('README.md').read() else 1)";
    for (argv, command, completes) in [
        (
            json!(["python3", "-I", "-c", script]),
            json!(["python3", "-I", "-c", "..."]),
            true,
        ),
        (
            json!(["python3", "-I", "-c", script]),
            json!(["python3", "-I", "-c", script]),
            true,
        ),
        (json!(["python3", "-I", "-c", script]), Value::Null, true),
        (
            json!(["cat", "README.md"]),
            json!(["python3", "-I", "-c", script]),
            false,
        ),
    ] {
        let (_p, s, o) = setup();
        let mut e = evidence('a');
        s.write(|db| {
            let receipt = json!({"tool_call_ref":"good","argv":argv,"cwd":"/fixture","profile":"development",
                "complete":true,"exit_code":0,"failure":null,"revision_digest":"a".repeat(64),
                "large_output_id":"good","output":"","byte_count":0});
            db.execute("INSERT INTO runtime_requests VALUES ('t','good','c','command_run','bound',?)",[receipt.to_string()])?;
            db.execute("INSERT INTO large_outputs VALUES ('good','t','c','terminal',?,'fixture',0,0,0,NULL,NULL,'now')",
                ["b".repeat(64)])?;
            Ok(())
        })
        .unwrap();
        e.artifacts.insert("good".into(), "b".repeat(64));
        let mut check = json!({"name":"readme check","outcome":"passed","tool_call_ref":"good"});
        if !command.is_null() {
            check["command"] = command.clone();
        }
        let normalized = s
            .read(|db| {
                let mut runs = worker_checks::load_runs(db, "t", "c")?;
                worker_checks::observe_outputs(db, "t", &mut runs, &e.artifacts)?;
                worker_checks::evaluate(&[check.clone()], &runs, e.project_digest.as_deref())
            })
            .unwrap();
        e.artifacts.insert("r".into(), "f".repeat(64));
        s.write(|db| {
            publish(db, "a", "r")?;
            record_result_tx(
                db,
                "t",
                "a",
                &json!({"report_ref":"r","summary":"done","checks":normalized}),
                &e,
            )?;
            add_review_tx(db, "t", &e)?;
            Ok(())
        })
        .unwrap();
        verified(&s, &o, &e);
        e.workers
            .insert("xa".into(), ProcessObservation::ConfirmedExited);
        let result = s.write(|db| complete_tx(db, "t", &e));
        if completes {
            assert!(result.is_ok(), "{command}: {result:?}");
            assert_eq!(state(&s), "COMPLETED");
        } else {
            assert_eq!(
                result.unwrap_err().code(),
                "completion_unresolved_worker_check"
            );
        }
    }
}

#[test]
fn expected_nonzero_worker_check_completes_after_reverification() {
    expected_worker_check_completes_after_reverification(1);
}

#[test]
fn explicit_zero_worker_check_completes_after_reverification() {
    expected_worker_check_completes_after_reverification(0);
}

fn expected_worker_check_completes_after_reverification(exit_code: i64) {
    use cortex_core::lifecycle::worker_checks;
    let (_p, s, o) = setup();
    let mut e = evidence('a');
    let marker = if exit_code == 0 {
        "marker-that-must-exist"
    } else {
        "marker-that-must-not-exist"
    };
    let argv = json!(["test", "-e", marker]);
    let receipt = json!({"tool_call_ref":"expected","argv":argv,"cwd":"/fixture","profile":"development",
        "complete":true,"exit_code":exit_code,"failure":null,"revision_digest":"a".repeat(64),
        "large_output_id":"expected","output":"","byte_count":0});
    s.write(|db| {
        db.execute("INSERT INTO runtime_requests VALUES ('t','expected','c','command_run','bound',?)", [receipt.to_string()])?;
        db.execute("INSERT INTO large_outputs VALUES ('expected','t','c','terminal',?,'fixture',0,0,?,NULL,NULL,'now')",
            ("b".repeat(64), exit_code))?;
        Ok(())
    }).unwrap();
    e.artifacts.insert("expected".into(), "b".repeat(64));
    let check = json!({"name":"marker state","outcome":"passed","tool_call_ref":"expected",
        "expected_exit_code":exit_code});
    s.write(|db| {
        db.execute(
            "UPDATE large_outputs SET exit_code=2 WHERE id='expected'",
            [],
        )?;
        let mut runs = worker_checks::load_runs(db, "t", "c")?;
        worker_checks::observe_outputs(db, "t", &mut runs, &e.artifacts)?;
        let checks = worker_checks::evaluate(&[check.clone()], &runs, e.project_digest.as_deref())?;
        assert_eq!(checks[0]["outcome"], "unverified");
        assert_eq!(checks[0]["evidence_gap"], "call_incomplete");
        db.execute(
            "UPDATE large_outputs SET exit_code=? WHERE id='expected'",
            [exit_code],
        )?;
        Ok(())
    })
    .unwrap();
    let checks = s
        .read(|db| {
            let mut runs = worker_checks::load_runs(db, "t", "c")?;
            worker_checks::observe_outputs(db, "t", &mut runs, &e.artifacts)?;
            worker_checks::evaluate(&[check], &runs, e.project_digest.as_deref())
        })
        .unwrap();
    assert_eq!(checks[0]["outcome"], "passed", "{}", checks[0]);
    assert_eq!(checks[0]["evidence_strength"], "verified");
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| {
        publish(db, "a", "r")?;
        record_result_tx(
            db,
            "t",
            "a",
            &json!({"report_ref":"r","summary":"done","checks":checks}),
            &e,
        )?;
        add_review_tx(db, "t", &e)?;
        Ok(())
    })
    .unwrap();
    verified(&s, &o, &e);
    e.workers
        .insert("xa".into(), ProcessObservation::ConfirmedExited);
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "COMPLETED");
}
// Ignored-file changes (or an unobservable ignored set) never take the no-change waiver.
#[test]
fn ignored_file_changes_or_unobserved_ignored_files_refuse_the_waiver() {
    for (before, after) in [
        (Some("1"), Some("2")),
        (Some("1"), None),
        (None, Some("1")),
        (None, None),
    ] {
        let mut baseline = evidence('a');
        baseline.ignored_digest = before.map(|s| s.repeat(64));
        let (_p, s, _) = setup_with_baseline(&baseline);
        let mut e = evidence('a');
        e.ignored_digest = after.map(|s| s.repeat(64));
        finish_execution(&s, &mut e);
        s.write(|db| add_review_tx(db, "t", &e)).unwrap();
        assert_eq!(state(&s), "REVIEWING", "{before:?} -> {after:?}");
        s.read(|db| {
            let waived: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='REVIEW_NOT_REQUIRED')",
                [],
                |r| r.get(0),
            )?;
            assert!(!waived, "{before:?} -> {after:?}");
            Ok(())
        })
        .unwrap();
    }
}
// The 128-step progress budget is persisted: reopening the store continues the count, and
// only an owner action or a driver stop starts a fresh budget.
#[test]
fn progress_budget_survives_restart_and_resets_on_owner_action() {
    use cortex_core::lifecycle::progress::spend_tx;
    let (p, s, _) = setup();
    for _ in 0..127 {
        s.write(|db| spend_tx(db, "t", 128)).unwrap();
    }
    drop(s);
    let s = p.open();
    s.write(|db| spend_tx(db, "t", 128)).unwrap();
    let error = s.write(|db| spend_tx(db, "t", 128)).unwrap_err();
    assert_eq!(error.code(), "native_progress_limit");
    for event in ["NATIVE_DRIVER_STOPPED", "USER_STEERING", "TURN_INTERRUPTED"] {
        s.write(|db| event_tx(db, "t", event, json!({}))).unwrap();
        s.write(|db| spend_tx(db, "t", 1)).unwrap();
        assert_eq!(
            s.write(|db| spend_tx(db, "t", 1)).unwrap_err().code(),
            "native_progress_limit"
        );
    }
}

// Metadata-only or incomplete observations (restored mtimes) never take either waiver.
#[test]
fn metadata_only_or_incomplete_observations_refuse_the_waiver() {
    for (metadata_only, incomplete) in [(true, false), (false, true)] {
        let (_p, s, _) = setup();
        let mut e = evidence('a');
        e.metadata_only = metadata_only;
        e.incomplete = incomplete;
        finish_execution(&s, &mut e);
        s.write(|db| add_review_tx(db, "t", &e)).unwrap();
        assert_eq!(state(&s), "REVIEWING", "{metadata_only}/{incomplete}");
    }
}
// Fix specialization is based on the affected files and retained author.
#[test]
fn new_review_fixes_use_general_with_domain_competencies() {
    for (original, finding, expected) in [
        (
            "worker-qa-engineer",
            json!({"files":["SECURITY.md","docs/a.md"],"fix":"Update docs"}),
            json!(["documentation"]),
        ),
        (
            "worker-qa-engineer",
            json!({"files":["crates/a/src/lib.rs"],"fix":"Fix code"}),
            json!(["backend"]),
        ),
        (
            "worker-qa-engineer",
            json!({"files":["packages/ui/src/view.tsx","crates/a/src/lib.rs"],"fix":"Fix both"}),
            json!(["backend", "frontend"]),
        ),
        (
            "worker-data-engineer",
            json!({"files":["crates/a/tests/flow.rs","ui/a.test.tsx"],"fix":"Repair tests"}),
            json!(["testing"]),
        ),
        (
            "worker-data-engineer",
            json!({"files":["src/data.rs"],"fix":"Repair conversion","role":"devops-engineer"}),
            json!(["data"]),
        ),
        (
            "worker-qa-engineer",
            json!({"files":["scripts/build.sh"],"fix":"Fix the build script","role":"general"}),
            json!(["operations"]),
        ),
        (
            "worker-general",
            json!({"files":["packages/ui/src/view.tsx"],"fix":"Fix product UI"}),
            json!(["frontend"]),
        ),
    ] {
        let (_p, s, _) = setup();
        let mut e = evidence('b');
        finish_execution(&s, &mut e);
        s.write(|db| {
            db.execute("UPDATE runtime_nodes SET role=?,scope_json=? WHERE node_id='n'", (original,finding["files"].to_string()))?;
            if original == "worker-general" {
                cortex_core::lifecycle::plan::record_node_routing_tx(db, "t", "n",
                    &json!({"competencies":["testing"],"work_kind":"testing"}))?;
            }
            add_review_tx(db, "t", &e)?;
            let mut finding = finding.clone();
            finding["node"] = json!("n");
            finding["cross_cutting"] = json!(true);
            db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
                [json!({"verdict":"REQUEST_CHANGES","summary":"s","report_ref":"review","findings":[finding]}).to_string()])?;
            settle_review_fixture(db)?;
            cortex_core::lifecycle::review::advance_tx(db, "t")?;
            support::authorize_review_repair(db, "t")?;
            let own: String = db.query_row("SELECT role FROM runtime_nodes WHERE node_id='n'", [], |r| r.get(0))?;
            let fixed: String = db.query_row("SELECT role FROM runtime_nodes WHERE node_id='_fix_1_n'", [], |r| r.get(0))?;
            let plan: String = db.query_row("SELECT plan_json FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
            assert_eq!(own, original, "retained author identity");
            assert_eq!(fixed, "worker-general", "{finding}");
            let routing = cortex_core::lifecycle::plan::node_routing(&serde_json::from_str(&plan)?, "_fix_1_n");
            assert_eq!(routing["competencies"], expected, "{finding}");
            Ok(())
        }).unwrap();
    }
}

/// Owner store 2026-11-21: the owner answered "close as is" ten times while each
/// closing review re-raised the same declined reads as an owner decision. An owner
/// decision already routed and answered becomes a disclosed limit instead of
/// another question; a new one is still routed to the owner.
#[test]
fn an_answered_owner_decision_is_disclosed_not_asked_again() {
    for answered in [false, true] {
        let (_p, s, _) = setup();
        let mut e = evidence('b');
        finish_execution(&s, &mut e);
        let (state, disclosed) = s
            .write(|db| {
                let blocked = json!([{"item":"art/wide.json","blocker":"owner_decision","reason":"the owner declined the read"}]);
                event_tx(db, "t", "REVIEW_DEAD_END_ROUTED", json!({"review":"_review_0","revision":1,"blocked":blocked}))?;
                if answered {
                    event_tx(db, "t", "USER_ANSWER_RECEIVED", json!({"question_id":"pq_1"}))?;
                }
                add_review_tx(db, "t", &e)?;
                db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE node_id='_review_1'",
                    [json!({"verdict":"INCOMPLETE","summary":"s","report_ref":"review","findings":[],
                        "not_covered":[{"item":"art/wide.json","blocker":"owner_decision","reason":"the owner declined the read"}]}).to_string()])?;
                cortex_core::lifecycle::review::advance_tx(db, "t")?;
                let disclosed: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type='REVIEW_LIMIT_DISCLOSED'", [], |r| r.get(0))?;
                Ok((cortex_core::lifecycle::domain::task_tx(db, "t")?.0, disclosed))
            })
            .unwrap();
        if answered {
            assert_eq!((state, disclosed), (TaskState::Verifying, 1));
        } else {
            assert_ne!(state, TaskState::Verifying);
            assert_eq!(disclosed, 0);
        }
    }
}

/// An owner's answer to a question is an owner message: an `allow-write: <path>` in it
/// lifts the owner's own `deny-write` of that path like the Remove control; an answer
/// naming another path lifts nothing. Rule files carry no default protection at all.
#[test]
fn an_allow_write_answer_lifts_that_owner_denial() {
    use cortex_core::lifecycle::{event_tx, steering};
    for (answer, lifted) in [
        ("One, and allow-write: src/free.rs", false),
        ("allow-write: src/secret.rs — разрешить правку", true),
    ] {
        let (_p, s, _) = setup();
        assert!(s
            .read(|db| steering::rule_file_protections(db, "t"))
            .unwrap()
            .is_empty());
        s.write(|db| {
            event_tx(db, "t", "USER_STEERING", json!({"text":"deny-write: src/secret.rs","request":"m1","deny_write":["src/secret.rs"],"delivery":"boundary"}))?;
            Ok(())
        })
        .unwrap();
        let denied = |s: &Store| -> bool {
            s.read(|db| steering::write_denials(db, "t"))
                .unwrap()
                .iter()
                .any(|p| p == "src/secret.rs")
        };
        assert!(denied(&s));
        let q = ask(&s);
        s.write(|db| {
            assert!(answer_tx(
                db,
                "t",
                q["question_id"].as_str().unwrap(),
                answer,
                "text",
                None
            )?);
            Ok(())
        })
        .unwrap();
        assert_eq!(denied(&s), !lifted, "{answer}");
    }
}

/// Business store t_4797cc4c: the plan narrowed the goal to "preparation only, no
/// push", the review approved that stage, verification ran and the task completed
/// with the push undone. An approval that reports a goal outcome undelivered now
/// returns to the coordinator without any verification; only a full approval with
/// every outcome delivered is verified, exactly once, and completes.
#[test]
fn an_approved_stage_that_misses_the_goal_is_never_verified() {
    let outcomes = json!([{"id":"prepare","statement":"The changes are prepared"},
        {"id":"push","statement":"The changes are pushed to GitHub","deferred":"After preparation"}]);
    for delivered in [false, true] {
        let (_p, s, o) = setup();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                [json!({"verification":[["cargo","test","-p","x"]],"outcomes":outcomes,
                    "tasks":[{"id":"n","role":"worker-backend-dev","objective":"Work","dependencies":[],"scope":["src"],"delivers":["prepare"]}]}).to_string()])?;
            Ok(())
        })
        .unwrap();
        let mut e = evidence('b');
        finish_execution(&s, &mut e);
        s.write(|db| add_review_tx(db, "t", &e)).unwrap();
        e.artifacts.insert("review".into(), "e".repeat(64));
        let coverage =
            json!([{"id":"prepare","delivered":true},{"id":"push","delivered":delivered}]);
        s.write(|db| {
            bind(db, "_review_1", "ar", "xr", "cr")?;
            start_review_tx(db, "t", "ar", &e)?;
            publish(db, "ar", "review")?;
            // An approval must answer every goal outcome.
            assert_eq!(
                record_result_tx(db, "t", "ar",
                    &json!({"report_ref":"review","summary":"Approved","checks":[],"verdict":"APPROVE",
                        "goal_coverage":[{"id":"prepare","delivered":true}]}), &e)
                .unwrap_err()
                .code(),
                "review_goal_coverage_required"
            );
            record_result_tx(db, "t", "ar",
                &json!({"report_ref":"review","summary":"Approved","checks":[],"verdict":"APPROVE","goal_coverage":coverage}), &e)?;
            cortex_core::lifecycle::review::advance_tx(db, "t")?;
            Ok(())
        })
        .unwrap();
        let verifications = |s: &Store| -> i64 {
            s.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type LIKE 'VERIFICATION_%'", [], |r| r.get(0))?))
            .unwrap()
        };
        if !delivered {
            assert_eq!(state(&s), "RECOVERING");
            assert_eq!(verifications(&s), 0);
            let (reason, undelivered): (String, String) = s
                .read(|db| Ok((
                    db.query_row("SELECT json_extract(payload_json,'$.reason') FROM runtime_events WHERE type='RETURNED_TO_COORDINATOR'", [], |r| r.get(0))?,
                    db.query_row("SELECT json_extract(payload_json,'$.undelivered') FROM runtime_events WHERE type='REVIEW_GOAL_NOT_MET'", [], |r| r.get(0))?,
                )))
                .unwrap();
            assert_eq!(reason, "goal_not_met");
            assert!(undelivered.contains("push"), "{undelivered}");
            // The next plan keeps the outcomes and the verification that never ran.
            s.write(|db| {
                settle_recovery_tx(db, "t", TaskState::Planning)?;
                db.execute("UPDATE capacity_reservations SET state='released'", [])?;
                let delivered_now = json!([{"id":"prepare","statement":"The changes are prepared"},{"id":"push","statement":"The changes are pushed to GitHub"}]);
                let next = json!({"verification":[["cargo","test"]],"outcomes":delivered_now,
                    "tasks":[{"id":"push","role":"devops-engineer","objective":"Push","dependencies":[],"scope":["."],"delivers":["prepare","push"],"competencies":["operations"]}]});
                // A plan that leaves the owed command out is accepted: the runtime appends it.
                let accepted = plan::accept_tx(db, "t", "c", "next", &next)?;
                assert_eq!(accepted["verification_kept_by_runtime"], json!([{"argv":["cargo","test","-p","x"],"reason":"goal_not_met"}]));
                let stored: String = db.query_row("SELECT plan_json FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
                let stored: serde_json::Value = serde_json::from_str(&stored)?;
                assert_eq!(stored["verification"], json!([["cargo","test"],["cargo","test","-p","x"]]));
                Ok(())
            })
            .unwrap();
            continue;
        }
        assert_eq!(state(&s), "VERIFYING");
        s.write(|db| {
            retain_check_tx(db, "t", &o, "check", &["cargo".into(), "test".into(), "-p".into(), "x".into()],
                &CommandObservation { complete: true, exit_code: Some(0), receipt_ref: "fake-executor:1".into() }, &e)?;
            assert!(record_verification_tx(db, "t", &["check".into()], &e)?);
            reconciliation::submit_synthesis_tx(db, "t", &json!({"text":"Done","outcomes":[
                {"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"done","evidence":"review"}]}))?;
            Ok(())
        })
        .unwrap();
        assert_eq!(verifications(&s), 1);
        e.workers
            .insert("xa".into(), ProcessObservation::ConfirmedExited);
        e.workers
            .insert("xr".into(), ProcessObservation::ConfirmedExited);
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET synthesis='Unbound text' WHERE task_id='t'",
                [],
            )?;
            assert_eq!(
                complete_tx(db, "t", &e).unwrap_err().code(),
                "completion_goal_not_met"
            );
            db.execute(
                "UPDATE runtime_tasks SET synthesis='Done' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        s.write(|db| complete_tx(db, "t", &e)).unwrap();
        assert_eq!(state(&s), "COMPLETED");
    }
}

#[test]
fn revision_37_carries_only_the_18_approved_outcomes_and_keeps_all_three_checks() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Prepare, verify and publish the package", "owner")
        .unwrap();
    let approved: Vec<_> = (1..=18).map(|i| format!("part{i}")).collect();
    let mut outcomes: Vec<_> = approved
        .iter()
        .map(|id| json!({"id":id,"statement":format!("Package contains {id}")}))
        .collect();
    outcomes.push(json!({"id":"manifest","statement":"The manifest lists all parts"}));
    outcomes.push(json!({"id":"publish","statement":"Publish the package",
        "deferred":"Requires a verified package","after_verification":true}));
    let mut preparation = approved.clone();
    preparation.push("manifest".to_owned());
    let checks = json!([["cargo", "check"], ["cargo", "test"], ["cargo", "build"]]);
    let initial = json!({
        "outcomes":outcomes,"verification":checks,"verification_requires_outcomes":preparation,
        "tasks":[{"id":"prepare","role":"general","objective":"Prepare all parts and the manifest",
            "scope":["src"],"dependencies":[],"competencies":["backend"],"delivers":preparation}]
    });
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING',revision=35 WHERE task_id='t'",
                [],
            )?;
            plan::accept_tx(db, "t", "coordinator", "plan36", &initial)?;
            assert_eq!(task_tx(db, "t")?, (TaskState::PlanReady, 36));
            execution_baseline_tx(db, "t", &evidence('a'))?;
            Ok(())
        })
        .unwrap();
    record_execution(&store, "prepare", false);
    let mut observed = evidence('b');
    store
        .write(|db| {
            add_review_tx(db, "t", &observed)?;
            bind(db, "_review_1", "ar", "xr", "cr")?;
            start_review_tx(db, "t", "ar", &observed)
        })
        .unwrap();
    let summary =
        "All 18 parts are present. The manifest is incomplete and publication awaits verification.";
    let report = published_assignment_report(
        &store,
        "cr",
        "verification",
        "Package review",
        summary,
        summary,
    );
    observed
        .artifacts
        .insert(report.report_id.clone(), report.sha256.clone());
    let coverage: Vec<_> = outcomes
        .iter()
        .enumerate()
        .map(|(i, outcome)| json!({"id":outcome["id"],"delivered":i < approved.len()}))
        .collect();
    store.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','worker_result','ar','review36',?,'runtime','now')",
            [json!({"report_ref":report.report_id}).to_string()])?;
        record_result_tx(db, "t", "ar", &json!({
            "report_ref":report.report_id,"summary":summary,"checks":[],
            "verdict":"APPROVE","goal_coverage":coverage
        }), &observed)?;
        review::advance_tx(db, "t")?;
        assert_eq!(task_tx(db, "t")?, (TaskState::Recovering, 36));
        let missed: String = db.query_row(
            "SELECT json_extract(payload_json,'$.undelivered') FROM runtime_events
             WHERE task_id='t' AND type='REVIEW_GOAL_NOT_MET'", [], |row| row.get(0))?;
        assert_eq!(serde_json::from_str::<Value>(&missed)?, json!([outcomes[18]]));
        settle_recovery_tx(db, "t", TaskState::Planning)?;
        Ok(())
    }).unwrap();

    let capsule = store
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    let carry = &capsule["plan_summary"]["carry_forward_available"];
    let expected: Vec<_> = approved
        .iter()
        .map(|id| json!({"id":id,"report_ref":report.report_id}))
        .collect();
    assert_eq!(carry, &json!(expected));
    let required: Vec<_> = checks
        .as_array()
        .unwrap()
        .iter()
        .map(|argv| json!({"argv":argv,"reason":"goal_not_met"}))
        .collect();
    assert_eq!(
        capsule["plan_summary"]["required_verification"],
        json!(required)
    );
    let next = json!({
        "outcomes":outcomes,"carried_outcomes":carry,
        "verification":[checks[0]],"verification_requires_outcomes":preparation,
        "tasks":[{"id":"repair_manifest","role":"general","objective":"List missing parts in the manifest",
            "scope":["src"],"dependencies":[],"competencies":["backend"],"delivers":["manifest"]}]
    });
    let mut unapproved = next.clone();
    unapproved["carried_outcomes"][0]["id"] = json!("manifest");
    unapproved["tasks"][0]["delivers"] = json!([approved[0]]);
    assert_eq!(
        store
            .write(|db| plan::accept_tx(db, "t", "coordinator", "unapproved", &unapproved))
            .unwrap_err()
            .code(),
        "plan_carry_forward_unbound"
    );
    let mut premature = next.clone();
    premature["outcomes"][19] = json!({"id":"publish"});
    premature["tasks"][0]["delivers"] = json!(["manifest", "publish"]);
    assert_eq!(
        store
            .write(|db| plan::accept_tx(db, "t", "coordinator", "early", &premature))
            .unwrap_err()
            .code(),
        "plan_outcome_verification_pending"
    );
    store
        .write(|db| {
            let receipt = plan::accept_tx(db, "t", "coordinator", "plan37", &next)?;
            assert_eq!(task_tx(db, "t")?, (TaskState::PlanReady, 37));
            assert_eq!(
                receipt["verification_kept_by_runtime"],
                json!(&required[1..])
            );
            let stored: Value = serde_json::from_str(&db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |row| row.get::<_, String>(0),
            )?)?;
            assert_eq!(stored["verification"], checks);
            assert_eq!(stored["outcomes"], json!(outcomes));
            let bound: Vec<_> = approved
                .iter()
                .map(|id| {
                    json!({
                        "id":id,"report_ref":report.report_id,"report_digest":report.sha256,
                        "review_node":"_review_1","plan_revision":36
                    })
                })
                .collect();
            assert_eq!(stored["carried_outcomes"], json!(bound));
            let steps: String = db.query_row(
                "SELECT group_concat(node_id) FROM runtime_nodes WHERE task_id='t' AND revision=37",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(steps, "repair_manifest");
            assert_eq!(stored["tasks"][0]["delivers"], json!(["manifest"]));
            assert_eq!(
                complete_tx(db, "t", &observed).unwrap_err().code(),
                "completion_not_expected"
            );
            let passed: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type IN
             ('VERIFICATION_PASSED','VERIFIED_OUTCOMES_PENDING','SYNTHESIS_SUBMITTED')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(passed, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn explicitly_deferred_publication_waits_for_bound_verification() {
    publication_waits_for_bound_verification(true);
}

#[test]
fn legacy_accepted_deferred_publication_runs_preparation_checks() {
    publication_waits_for_bound_verification(false);
}

fn publication_waits_for_bound_verification(explicit: bool) {
    let (_p, store, owner) = setup();
    let mut preliminary = json!({
        "verification":[["cargo","test","-p","x"]],
        "outcomes":[
            {"id":"prepare","statement":"The changes are prepared"},
            {"id":"publish","statement":"The artifact is published",
                "deferred":"Requires a verified artifact","after_verification":true}
        ],
        "tasks":[{"id":"n","role":"general","objective":"Prepare the artifact",
            "dependencies":[],"scope":["src"],"delivers":["prepare"],"competencies":["operations"]}]
    });
    if explicit {
        preliminary["verification_requires_outcomes"] = json!(["prepare"]);
        let mut cycle = preliminary.clone();
        cycle["verification_requires_outcomes"] = json!(["publish"]);
        assert_eq!(
            plan::validate(&cycle).unwrap_err().code(),
            "plan_outcome_verification_order"
        );
        cycle["verification_requires_outcomes"] = json!([]);
        assert!(plan::validate(&cycle).is_ok());
        cycle
            .as_object_mut()
            .unwrap()
            .remove("verification_requires_outcomes");
        assert_eq!(
            plan::validate(&cycle).unwrap_err().code(),
            "verification_outcomes_required"
        );
    } else {
        preliminary["outcomes"][1]
            .as_object_mut()
            .unwrap()
            .remove("after_verification");
    }
    let mut publication = preliminary.clone();
    publication["outcomes"][1] = json!({"id":"publish","statement":"The artifact is published"});
    publication["tasks"][0]["delivers"] = json!(["prepare", "publish"]);
    publication["tasks"][0]["id"] = json!("publish_artifact");
    publication["tasks"][0]["objective"] =
        json!("Publish the prepared artifact with owner authorization");
    publication["verification"] = json!([["test", "-f", "published-manifest.json"]]);
    let mut contradictory = publication.clone();
    contradictory["outcomes"][1]["after_verification"] = json!(true);
    assert_eq!(
        plan::validate(&contradictory).unwrap_err().code(),
        "plan_outcome_verification_order"
    );
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET plan_json=?,state='PLANNING' WHERE task_id='t'",
                [preliminary.to_string()],
            )?;
            if explicit {
                assert_eq!(
                    plan::accept_tx(db, "t", "c", "too-soon", &publication)
                        .unwrap_err()
                        .code(),
                    "plan_outcome_verification_pending"
                );
            } else {
                event_tx(
                    db,
                    "t",
                    "PLAN_ACCEPTED",
                    json!({"revision":1,"plan":preliminary}),
                )?;
            }
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let mut observed = evidence('b');
    finish_execution(&store, &mut observed);
    store.write(|db| add_review_tx(db, "t", &observed)).unwrap();
    observed.artifacts.insert("approval".into(), "e".repeat(64));
    store.write(|db| {
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &observed)?;
        publish(db, "ar", "approval")?;
        record_result_tx(db, "t", "ar", &json!({
            "report_ref":"approval","summary":"Preparation approved","checks":[],"verdict":"APPROVE",
            "goal_coverage":[{"id":"prepare","delivered":true},{"id":"publish","delivered":false}]
        }), &observed)?;
        cortex_core::lifecycle::review::advance_tx(db, "t")
    }).unwrap();
    assert_eq!(state(&store), "VERIFYING");
    store.write(|db| {
        let argv = ["cargo".into(), "test".into(), "-p".into(), "x".into()];
        retain_check_tx(db, "t", &owner, "prep", &argv,
            &CommandObservation { complete: true, exit_code: Some(0), receipt_ref: "test-executor:prep".into() },
            &observed)?;
        assert!(record_verification_tx(db, "t", &["prep".into()], &observed)?);
        let (pass, pending, payload): (i64, i64, String) = db.query_row(
            "SELECT v.id,p.id,p.payload_json FROM runtime_events v JOIN runtime_events p USING(task_id)
             WHERE v.type='VERIFICATION_PASSED' AND p.type='VERIFIED_OUTCOMES_PENDING' AND v.task_id='t'",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
        assert!(pass < pending);
        let pending: serde_json::Value = serde_json::from_str(&payload)?;
        assert_eq!(pending["verification_event"], pass);
        assert_eq!(pending["outcomes"][0]["id"], "publish");
        Ok(())
    }).unwrap();
    assert_eq!(state(&store), "RECOVERING");
    store
        .write(|db| {
            settle_recovery_tx(db, "t", TaskState::Planning)?;
            db.execute("UPDATE capacity_reservations SET state='released'", [])?;
            plan::accept_tx(db, "t", "c", "publish-after-checks", &publication)?;
            Ok(())
        })
        .unwrap();
}

/// A worker whose objective is only partly done names what remains and may submit
/// that only at a dead end; the node then does not count as done.
#[test]
fn a_partly_done_objective_needs_a_dead_end_and_is_not_a_success() {
    let (_p, s, _) = setup();
    let mut e = evidence('b');
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| {
        publish(db, "a", "r")?;
        let partial = json!({"report_ref":"r","summary":"half","checks":[],"objective_status":"partial","remaining":["Push the branch"]});
        assert_eq!(
            record_result_tx(db, "t", "a", &partial, &e).unwrap_err().code(),
            "objective_partial_blocker_required"
        );
        let mut empty = partial.clone();
        empty["remaining"] = json!([]);
        empty["assignment_outcome"] = json!("failed");
        empty["blocker"] = json!({"kind":"missing_access","detail":"No push credentials"});
        assert_eq!(
            record_result_tx(db, "t", "a", &empty, &e).unwrap_err().code(),
            "objective_partial_blocker_required"
        );
        let mut blocked = partial.clone();
        blocked["assignment_outcome"] = json!("failed");
        blocked["blocker"] = json!({"kind":"missing_access","detail":"No push credentials"});
        record_result_tx(db, "t", "a", &blocked, &e)?;
        let status: String = db.query_row("SELECT status FROM runtime_nodes WHERE node_id='n'", [], |r| r.get(0))?;
        assert_eq!(status, "failed");
        Ok(())
    })
    .unwrap();
}

/// A superseded plan review (an earlier revision of the plan) never decides
/// completion: only the newest plan review's checks count.
#[test]
fn only_the_newest_plan_review_decides_worker_check_completion() {
    for newest_fails in [false, true] {
        let (_p, s, o) = setup();
        let mut e = evidence('a');
        finish_execution(&s, &mut e);
        let failing = json!({"name":"Read-only source search","outcome":"failed"});
        s.write(|db| {
            event_tx(db, "t", "SPRINT_PLANNING_BOUND", json!({"policy":sprint_planning::POLICY}))?;
            // Keep the superseded failed check in history and record each approval
            // against its own runtime-scheduled submission and assignment.
            for (round, checks) in [
                (1, json!([failing])),
                (2, if newest_fails { json!([failing]) } else { json!([]) }),
            ] {
                db.execute("UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'", [])?;
                let key = format!("plan-{round}");
                let tasks = json!([{"key":"work","title":"Work","description":format!("Work {round}"),"dependsOn":[]}]);
                let args = json!({"tasks":tasks,"request_key":key});
                sprint_planning::submit_tx(db, "t", "coordinator", &key, &args, &tasks)?;
                let node = format!("_plan_review_{round}");
                let assignment = format!("plan-review-assignment-{round}");
                let result = json!({"verdict":"APPROVE","report_ref":"r","report_digest":"f".repeat(64),
                    "project_digest":"a".repeat(64),"checks":checks});
                assert_eq!(
                    db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref=?,result_json=?
                        WHERE task_id='t' AND revision=1 AND node_id=?",
                        (&assignment, result.to_string(), &node))?,
                    1
                );
                event_tx(db, "t", "WORKER_COMPLETED", json!({"assignment_ref":assignment,"result":result}))?;
                review::advance_tx(db, "t")?;
            }
            Ok(())
        })
        .unwrap();
        verified(&s, &o, &e);
        e.workers
            .insert("xa".into(), ProcessObservation::ConfirmedExited);
        let result = s.write(|db| complete_tx(db, "t", &e));
        if newest_fails {
            assert_eq!(
                result.unwrap_err().code(),
                "completion_unresolved_worker_check"
            );
        } else {
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(state(&s), "COMPLETED");
        }
    }
}

#[test]
fn verification_outcome_dependencies_reject_deferred_audio_but_allow_preflight() {
    let mut plan = json!({
        "verification": [["test", "-f", "final.wav"]],
        "outcomes": [
            {"id":"measured_delivery_basis","statement":"Measured delivery basis"},
            {"id":"edition_package_check","statement":"Edition package check"},
            {"id":"narration","statement":"Narration", "deferred":"After checks", "after_verification":true},
            {"id":"mix_master","statement":"Master mix", "deferred":"After checks", "after_verification":true},
            {"id":"revised_audio","statement":"Revised audio", "deferred":"After checks", "after_verification":true},
            {"id":"package","statement":"Package", "deferred":"After checks", "after_verification":true},
            {"id":"qa","statement":"QA", "deferred":"After checks", "after_verification":true}
        ],
        "tasks": [{"id":"prepare","role":"general","objective":"Prepare delivery basis and check edition package",
            "dependencies":[],"scope":["."],"delivers":["measured_delivery_basis","edition_package_check"],"competencies":["operations"]}]
    });
    assert_eq!(
        plan::validate(&plan).unwrap_err().code(),
        "verification_outcomes_required"
    );
    plan["verification_requires_outcomes"] = json!(["revised_audio"]);
    assert_eq!(
        plan::validate(&plan).unwrap_err().code(),
        "plan_outcome_verification_order"
    );
    plan["verification"] = json!([["test", "-x", "/usr/bin/ffmpeg"]]);
    plan["verification_requires_outcomes"] = json!([]);
    assert!(plan::validate(&plan).is_ok());
    plan["verification_requires_outcomes"] = json!(["missing"]);
    assert_eq!(
        plan::validate(&plan).unwrap_err().code(),
        "invalid_verification_outcomes"
    );
}

#[test]
fn reviewed_outside_plan_decision_runs_alongside_independent_repair() {
    for answer_during_repair in [false, true] {
        reviewed_outside_plan_decision(answer_during_repair);
    }
}

fn reviewed_outside_plan_decision(answer_during_repair: bool) {
    let (_project, store, owner) = setup();
    let mut snapshot = evidence('b');
    finish_execution(&store, &mut snapshot);
    snapshot.artifacts.insert("review".into(), "e".repeat(64));
    let question = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [json!({
            "tasks":[{"id":"n","delivers":["local"]}],
            "outcomes":[{"id":"local","statement":"Local repair"},
                {"id":"remote","statement":"Remote searches","deferred":"Owner selects the execution window"},
                {"id":"publish","statement":"Publish","deferred":"After verification","after_verification":true}],
            "verification_requires_outcomes":[],"verification":[["cargo","test"]]
        }).to_string()])?;
        add_review_tx(db, "t", &snapshot)?;
        bind(db, "_review_1", "ar", "xr", "cr")?;
        start_review_tx(db, "t", "ar", &snapshot)?;
        publish(db, "ar", "review")?;
        record_result_tx(db, "t", "ar", &json!({"report_ref":"review","summary":"Correct local evidence",
            "checks":[],"verdict":"REQUEST_CHANGES","goal_coverage":[
                {"id":"local","delivered":false,"note":"Repair in scope"},
                {"id":"remote","delivered":false,"note":"Searches remain queued"},
                {"id":"publish","delivered":false,"note":"After checks"}],
            "findings":[{"node":"n","files":["src/file.rs"],"fix":"Correct the local analysis"}]}), &snapshot)?;
        settle_review_fixture(db)?;
        review::advance_tx(db,"t")?;
        support::authorize_review_repair(db, "t")?;
        let trigger = obstacles::decision_trigger(db,"t",None)?.unwrap();
        assert!(trigger.review_outcomes);
        let data: Value = serde_json::from_str(&trigger.detail)?;
        assert_eq!(data["report_ref"],"review");
        assert_eq!(data["outcomes"].as_array().unwrap().len(),1);
        assert_eq!(data["outcomes"][0]["id"],"remote");
        bind(db, "_fix_1_n","af","xf","cf")?;
        let channel = cortex_core::channels::issue_tx(db,"t",&owner,
            cortex_core::channels::Principal::OwnerDecision{obstacle:&trigger.obstacle})?;
        let args = json!({"question":"When should the remote searches run?",
            "options":["Keep them pending","Choose another window"],"recommended":1});
        let receipt = obstacles::ask_decision_tx(db,"t",&channel.channel_id,"ask",&args)?;
        assert_eq!(obstacles::ask_decision_tx(db,"t",&channel.channel_id,"ask",&args)?,receipt);
        Ok(receipt["question_id"].as_str().unwrap().to_owned())
    }).unwrap();
    snapshot.artifacts.insert("repair".into(), "d".repeat(64));
    store.write(|db| {
        if answer_during_repair {
            assert!(answer_tx(db,"t",&question,"Keep them pending","text",None)?);
            assert_eq!(add_review_tx(db,"t",&snapshot).unwrap_err().code(),"execution_incomplete");
        }
        publish(db,"af","repair")?;
        record_result_tx(db,"t","af",&json!({"report_ref":"repair","summary":"Corrected local analysis","checks":[]}),&snapshot)?;
        if !answer_during_repair {
            assert_eq!(add_review_tx(db,"t",&snapshot).unwrap_err().code(),"review_outcome_decision_pending");
            assert!(answer_tx(db,"t",&question,"Keep them pending","text",None)?);
        }
        assert!(!answer_tx(db,"t",&question,"Keep them pending","text",None)?);
        add_review_tx(db,"t",&snapshot)?;
        assert!(add_review_tx(db,"t",&snapshot).is_err());
        let refs:(i64,i64,i64) = db.query_row("SELECT
            (SELECT count(*) FROM runtime_nodes WHERE stage='review'),
            (SELECT count(*) FROM runtime_nodes WHERE assignment_ref='af' AND status='completed' AND json_extract(result_json,'$.report_ref')='repair'),
            (SELECT count(*) FROM runtime_events WHERE type='RETURNED_TO_COORDINATOR')",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
        assert_eq!(refs,(1,1,1));
        Ok(())
    }).unwrap();
    assert_eq!(state(&store), "RECOVERING");
    store
        .write(|db| {
            settle_recovery_tx(db, "t", TaskState::Planning)?;
            let next = support::with_goal(&json!({
                "tasks":[{"id":"status","role":"general","objective":"Document the selected window",
                    "scope":["docs"],"dependencies":[],"delivers":["window"]}],
                "verification":[["cargo","test"]],"verification_requires_outcomes":[],
                "outcomes":[{"id":"window","statement":"Record the selected window"},
                    {"id":"local","deferred":"Already repaired in the previous revision"},
                    {"id":"remote","deferred":"Owner kept the searches pending"},
                    {"id":"publish","deferred":"After verification","after_verification":true}]
            }));
            let receipt = plan::accept_tx(db, "t", "coordinator", "next-plan", &next)?;
            assert_eq!(
                plan::accept_tx(db, "t", "coordinator", "next-plan", &next)?,
                receipt
            );
            assert!(review::outside_plan_decision(db, "t")?.is_none());
            let nodes: String = db.query_row(
                "SELECT group_concat(node_id) FROM runtime_nodes WHERE task_id='t' AND revision=2",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(nodes, "status");
            Ok(())
        })
        .unwrap();
}

#[test]
fn textual_worker_choices_do_not_lift_owner_write_denials() {
    use cortex_core::lifecycle::{steering, waits::QuestionPresentation};

    let label = "Keep the old path named in allow-write: src/protected.rs";
    let forms = [QuestionForm {
        question: "Keep it?".into(),
        description: None,
        options: vec![label.into(), "Use a different path".into()],
    }];
    for (answer, explicit_still_denied) in [
        (label.to_owned(), true),
        (format!("{label}\n\nallow-write: src/explicit.rs"), false),
        (
            "Proceed with the fallback. allow-write: src/explicit.rs".into(),
            false,
        ),
    ] {
        let (_project, store, _) = setup();
        store
            .write(|db| {
                event_tx(
                    db,
                    "t",
                    "USER_STEERING",
                    json!({"deny_write":["src/protected.rs","src/explicit.rs"]}),
                )?;
                let presentation = || QuestionPresentation {
                    forms: &forms,
                    topics: &[],
                };
                let card = waits::request_mediated_question_tx(
                    db,
                    "t",
                    "c",
                    "ask",
                    presentation(),
                    presentation(),
                )?;
                assert!(waits::answer_tx(
                    db,
                    "t",
                    card["question_id"].as_str().unwrap(),
                    &answer,
                    "text",
                    Some("owner"),
                )?);
                let held = steering::write_denials(db, "t")?;
                assert!(held.iter().any(|path| path == "src/protected.rs"));
                assert_eq!(
                    held.iter().any(|path| path == "src/explicit.rs"),
                    explicit_still_denied
                );
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn stale_continuation_and_pause_do_not_consume_a_prompt() {
    use driver_step::{prepare_continuation_tx, Continuation};
    let (_p, store, owner) = setup();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        assert!(matches!(prepare_continuation_tx(db,"t",&owner,(TaskState::Planning,0),None)?, Continuation::Recheck { .. }));
        db.execute("UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='t'", [])?;
        assert!(matches!(prepare_continuation_tx(db,"t",&owner,(TaskState::Planning,1),None)?, Continuation::Stop));
        assert_eq!(db.query_row("SELECT COUNT(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_COORDINATOR_CONTINUED'",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    }).unwrap();
}

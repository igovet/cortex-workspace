//! Worker endings preserve the exact failed attempts and existing evidence for
//! coordinator recovery. Capacity admission retains its runtime backoff.
mod support;
use cortex_core::{
    lifecycle::{automatic, event_tx, repair_checks, TaskMachine},
    ports::ProcessObservation,
    scheduler::retry::*,
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;

fn setup(revision: i64) -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING',revision=?",
            [revision],
        )?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
/// A running node of `revision` bound to a provisioned, now terminated attempt.
fn running(
    db: &Transaction<'_>,
    revision: i64,
    node: &str,
    assignment: &str,
    attempt: &str,
    channel: &str,
) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
        VALUES ('t',?,?,'worker-code-reviewer','review','[]','[\".\"]','review','running',?)",(revision,node,assignment))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-code-reviewer','ready','terminated',?,?,1,'now','now')",(assignment,attempt,channel,format!("es-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now')",(channel,assignment,attempt))?;
    event_tx(
        db,
        "t",
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":assignment,"node":node,"revision":revision}),
    )?;
    Ok(())
}
fn retry(s: &Store, assignment: &str, attempt: &str, now: f64) -> CoreResult<()> {
    s.write(|db| {
        retry_lost_tx(
            db,
            "t",
            &RetryObservation {
                assignment,
                attempt: Some(attempt),
                process: ProcessObservation::ConfirmedExited,
                now,
                window: RetryWindow::default(),
            },
        )
    })
}
fn events(s: &Store, kind: &str) -> Vec<Value> {
    s.read(|db| {
        Ok(db
            .prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id",
            )?
            .query_map([kind], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })
    .unwrap()
    .iter()
    .map(|raw| serde_json::from_str(raw).unwrap())
    .collect()
}

#[test]
fn a_turn_ended_after_refused_results_requires_coordinator_recovery() {
    let (_p, s) = setup(2);
    let a = "542ea56a3a11fe8e600017059a2630fa66e18744ade274d1ff7cd7499f15fa97";
    let x = "xa_fd437a75582043149d2e15d9a553214e";
    s.write(|db| {
        running(db, 2, "_review_1", a, x, "ch_365610c7fff8")?;
        for _ in 0..2 {
            event_tx(db,"t","WORKER_RESULT_REFUSED",json!({"assignment_ref":a,"attempt":x,"channel_id":"ch_365610c7fff8",
                "code":"review_file_coverage_required","missing":["channels/life-is-broken/README.md (current complete read is missing or stale)"]}))?;
        }
        event_tx(db,"t","NATIVE_TURN_SETTLED",json!({"channel_id":"ch_365610c7fff8","stop_reason":"end_turn","writer":false}))?;
        assert!(record_attempt_ending_tx(db,"t",a,x,"turn_ended","result_refused",
            &json!({"cause":"turn_ended","refused_results":2,"last_refusal":"review_file_coverage_required"}))?);
        // Recorded once per attempt.
        assert!(!record_attempt_ending_tx(db,"t",a,x,"turn_ended","result_refused",&json!({}))?);
        Ok(())
    })
    .unwrap();
    retry(&s, a, x, 1795214029.1236641).unwrap();
    let failure = events(&s, "WORKER_FAILED").pop().unwrap();
    assert_eq!(failure["failure_class"], "result_refused");
    assert_eq!(failure["coordinator_recovery"], true);
    assert_eq!(
        failure["ending"]["last_refusal"],
        "review_file_coverage_required"
    );
    assert_eq!(events(&s, "ATTEMPT_ENDED").len(), 1);
    assert!(events(&s, "ASSIGNMENT_RETRIED").is_empty());
    assert!(!s
        .read(|db| automatic::node_escalated(db, "t", "_review_1", 2))
        .unwrap());
}

#[test]
fn owner_paused_review_reaches_coordinator_with_its_exact_ending() {
    use cortex_core::{lifecycle::{completion, domain, execution}, ownership::OwnerEpoch, scheduler, TaskState};

    let (_p, store) = setup(2);
    let owner = OwnerEpoch { owner: "owner".into(), epoch: 1 };
    let ending = json!({"origin":"owner","owner_paused":true});
    store.write(|db| {
        for _ in 0..cortex_core::lifecycle::MAX_AUTONOMOUS_COORDINATOR_RETURNS {
            event_tx(db, "t", "RETURNED_TO_COORDINATOR", json!({"reason":"worker_failed"}))?;
        }
        running(db, 2, "_review_1", "ar", "xr", "cr")?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',2,'_review_2','worker-code-reviewer','Review','[]','[]','review','completed','other','{}')", [])?;
        for node in ["_review_1", "_review_2"] {
            event_tx(db, "t", "REVIEW_RERUN", json!({"revision":2,"rerun":node,"slice_group":"_review_1@2"}))?;
        }
        // A late record for the same node name on a superseded revision
        // must not hide the interrupted member of the current review.
        event_tx(db, "t", "REVIEW_RERUN", json!({"revision":1,"rerun":"_review_2","slice_group":"old@1"}))?;
        record_attempt_ending_tx(db, "t", "ar", "xr", "native_task_interrupted", "owner_paused", &ending)?;
        execution::advance_tx(&store, db, "t", &owner, &scheduler::policy::NativePolicy::default(),
            RetryWindow::default, execution::Observation {
                state: TaskState::Reviewing, revision: 2, checkout_wait: false, checkout_busy: false,
                defer_read_only: false, write_baseline: false, observe_execution: false,
                failed_through: 0, e: &completion::EvidenceSnapshot::default(), baseline_manifest: None,
            })?;
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Recovering, 2));
        assert_eq!(lineage_infrastructure_retries(db, "t", "_review_1")?, 0);
        let unfinished: bool = db.query_row("SELECT status='failed' AND result_json IS NULL
            FROM runtime_nodes WHERE assignment_ref='ar'", [], |row| row.get(0))?;
        assert!(unfinished);
        Ok(())
    }).unwrap();
    let failure = events(&store, "WORKER_FAILED").pop().unwrap();
    assert_eq!(failure["reason"], "owner_paused");
    assert_eq!(failure["ending"], ending);
    let returned = events(&store, "RETURNED_TO_COORDINATOR").pop().unwrap();
    assert_eq!(returned["reason"], "owner_paused");
    assert_eq!(returned["handoff"]["assignment_ref"], "ar");
    assert_eq!(returned["worker_ending"]["attempt_id"], "xr");
    assert!(events(&store, "ASSIGNMENT_RETRIED").is_empty());
}

#[test]
fn legacy_interruption_before_first_delivery_is_bound_to_the_paused_attempt() {
    for case in ["owner", "late", "wrong_channel", "wrong_assignment", "runtime"] {
        let (_project, store) = setup(2);
        store.write(|db| {
            running(db, 2, "work", "a", "x", "channel")?;
            event_tx(db, "t", "NATIVE_SESSION_CONFIGURED", json!({
                "assignment":if case=="wrong_assignment" {"other"} else {"a"},
                "channel_id":if case=="wrong_channel" {"other"} else {"channel"}
            }))?;
            event_tx(db, "t", "NATIVE_WORKER_BRIEF_RETAINED", json!({"brief":{"assignment_ref":"a"}}))?;
            let pause = |db: &Transaction<'_>| event_tx(db, "t", "OWNER_TASK_PAUSED",
                json!({"initiator":if case=="runtime" {"runtime"} else {"owner"}}));
            if case != "late" { pause(db)?; }
            assert_eq!(owner_pause_during_attempt(db,"t","x")?.is_some(), case=="owner");
            record_attempt_ending_tx(db,"t","a","x","native_task_interrupted","runtime_restart",
                &json!({"origin":"runtime","owner_paused":false}))?;
            if case=="late" { pause(db)?; }
            Ok(())
        }).unwrap();
        retry(&store,"a","x",1.).unwrap();
        let failure = events(&store,"WORKER_FAILED").pop().unwrap();
        let class = if case=="owner" {"owner_paused"} else {"runtime_restart"};
        assert_eq!(failure["reason"],class,"{case}");
        assert_eq!(failure["failure_class"],class,"{case}");
        assert_eq!(failure["ending"]["owner_paused"],case=="owner","{case}");
        assert_eq!(events(&store,"ATTEMPT_ENDED")[0]["failure_class"],"runtime_restart");
        assert!(events(&store,"ASSIGNMENT_RETRIED").is_empty());
        assert_eq!(store.read(|db| lineage_infrastructure_retries(db,"t","work")).unwrap(),0);
    }
}

#[test]
fn legacy_retired_claim_hands_the_coordinator_the_ordered_owner_pause() {
    use cortex_core::{lifecycle::{completion, execution}, ownership::OwnerEpoch, scheduler, TaskState};
    let (_project,store) = setup(2);
    store.write(|db| {
        running(db,2,"_review_1","a","x","channel")?;
        event_tx(db,"t","REVIEW_RERUN",json!({"revision":2,"rerun":"_review_1","slice_group":"_review_1@2"}))?;
        event_tx(db,"t","NATIVE_SESSION_CONFIGURED",json!({"channel_id":"channel","assignment":"a"}))?;
        let pause = event_tx(db,"t","OWNER_TASK_PAUSED",json!({"initiator":"owner"}))?;
        record_attempt_ending_tx(db,"t","a","x","native_task_interrupted","runtime_restart",&json!({"origin":"runtime","owner_paused":false}))?;
        db.execute("UPDATE runtime_nodes SET status='failed' WHERE assignment_ref='a'",[])?;
        event_tx(db,"t","WORKER_FAILED",json!({"revision":2,"node":"_review_1","assignment_ref":"a",
            "attempt_id":"x","cause":"native_task_interrupted","reason":"worker_attempt_lost",
            "failure_class":"runtime_restart","ending":{"origin":"runtime","owner_paused":false},"coordinator_recovery":true}))?;
        execution::advance_tx(&store,db,"t",&OwnerEpoch{owner:"owner".into(),epoch:1},&scheduler::policy::NativePolicy::default(),
            RetryWindow::default,execution::Observation{state:TaskState::Reviewing,revision:2,checkout_wait:false,checkout_busy:false,
                defer_read_only:false,write_baseline:false,observe_execution:false,failed_through:0,
                e:&completion::EvidenceSnapshot::default(),baseline_manifest:None})?;
        let handoff:String=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='RETURNED_TO_COORDINATOR'",[],|r|r.get(0))?;
        let handoff:Value=serde_json::from_str(&handoff)?;
        assert_eq!(handoff["reason"],"owner_paused");
        assert_eq!(handoff["worker_ending"]["ending"]["pause_attribution"]["owner_pause_event"],pause);
        Ok(())
    }).unwrap();
    assert_eq!(events(&store,"WORKER_FAILED")[0]["reason"],"worker_attempt_lost");
    assert!(events(&store,"ASSIGNMENT_RETRIED").is_empty());
}

/// A native authority loss is a route outage, not an ordinary transport loss.
/// Retain the exact connection observation for the coordinator.
#[test]
fn an_expired_native_login_publishes_route_unavailable_for_the_next_dispatch() {
    let (_p, s) = setup(2);
    let a = "auth-assignment";
    let x = "auth-attempt";
    s.write(|db| {
        running(db, 2, "_review_1", a, x, "auth-channel")?;
        event_tx(
            db,
            "t",
            "NATIVE_ROUTE_SELECTED",
            json!({
                "assignment_ref": a,
                "engine": "claude-agent-acp",
                "model": "sonnet",
                "connection_id": "cn_claude",
            }),
        )?;
        record_attempt_ending_tx(
            db,
            "t",
            a,
            x,
            "engine_authentication_required",
            "authorization_loss",
            &json!({"transport_close":"authority_refused","auth_replay_safe":true}),
        )?;
        Ok(())
    })
    .unwrap();
    retry(&s, a, x, 1795214029.0).unwrap();
    let unavailable = events(&s, "ROUTE_UNAVAILABLE");
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0]["connection_id"], "cn_claude");
    assert_eq!(unavailable[0]["engine"], "claude-agent-acp");
    assert!(unavailable[0]["model"].is_null());
    assert_eq!(unavailable[0]["observed_model"], "sonnet");
    assert_eq!(unavailable[0]["reason"], "engine_authentication_required");
    let failure = events(&s, "WORKER_FAILED").pop().unwrap();
    assert_eq!(failure["failure_class"], "authorization_loss");
    assert!(events(&s, "ASSIGNMENT_RETRIED").is_empty());
}

#[test]
fn a_vanished_process_keeps_its_ending_and_finished_sibling() {
    let (_p, s) = setup(2);
    let a = "a2f4badfdb49546779365b67c067bf45dd321b0f9466191e373c57f0995f589e";
    let x = "xa_b02583faf8514a8db8947b1140c114c1";
    s.write(|db| {
        running(db, 2, "_review_1", a, x, "ch_e143d2901979")?;
        db.execute(
            "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,result_json)
             VALUES ('t',2,'independent','worker-explorer','inspect','[]','[]','execution','completed',?)",
            [r#"{"status":"completed"}"#],
        )?;
        event_tx(db,"t","NATIVE_PERMISSION_DECIDED",json!({"channel_id":"ch_e143d2901979","decider":"runtime",
            "outcome":{"optionId":"cancel","outcome":"selected"},"rule":"read_only","turn_generation":4}))?;
        record_attempt_ending_tx(db,"t",a,x,"process_exited","worker_lost",
            &json!({"cause":"process_exited","exit":"signal:9","exited_unprompted":true,"transport_close":"eof",
                "runtime_cancel":"read_only_permission","stderr_tail":""}))?;
        Ok(())
    })
    .unwrap();
    retry(&s, a, x, 1795214120.05599).unwrap();
    retry(&s, a, x, 1795214121.0).unwrap();
    let failures = events(&s, "WORKER_FAILED");
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_class"], "worker_lost");
    assert_eq!(failure["ending"]["runtime_cancel"], "read_only_permission");
    assert_eq!(failure["ending"]["exit"], "signal:9");
    assert_eq!(
        failure["retry_basis"]["invalidated_result"]["attempt_id"],
        x
    );
    assert!(events(&s, "ASSIGNMENT_RETRIED").is_empty());
    s.read(|db| {
        let (status, assignment): (String, String) = db.query_row(
            "SELECT status,assignment_ref FROM runtime_nodes WHERE task_id='t' AND node_id='_review_1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((status.as_str(), assignment.as_str()), ("failed", a));
        let result: String = db.query_row(
            "SELECT result_json FROM runtime_nodes WHERE task_id='t' AND node_id='independent'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(result, r#"{"status":"completed"}"#);
        Ok(())
    }).unwrap();
}

#[test]
fn capacity_wait_backoff_never_changes_strategy() {
    let (_p, s) = setup(1);
    s.write(|db| {
        for _ in 0..INFRASTRUCTURE_RETRY_CAP {
            event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({
                "node":"n","revision":1,"route_failure":true,"failure_class":"capacity_unavailable"
            }))?;
        }
        running(db, 1, "n", "a", "x", "c")?;
        record_attempt_ending_tx(db, "t", "a", "x", "native_capacity_unavailable",
            "capacity_unavailable", &json!({"cause":"admission"}))?;
        Ok(())
    }).unwrap();
    retry(&s, "a", "x", 50.0).unwrap();
    let next = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(
        next["retry_not_before"],
        json!(50.0 + INFRASTRUCTURE_WAIT_FIRST)
    );
    assert_eq!(events(&s, CAPACITY_WAIT_DECIDED).len(), 1);
    assert!(events(&s, "WORKER_FAILED").is_empty());
}

#[test]
fn parallel_claim_checks_receipts_after_a_known_exit() {
    let (_p, s) = setup(1);
    s.write(|db| {
        running(db, 1, "n", "a", "x", "c")?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
        db.execute("UPDATE runtime_nodes SET stage='execution',role='worker-general' WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('t',1,'peer','worker-explorer','Independent','[]','[]','execution','pending',NULL,NULL)", [])?;
        for (request, receipt) in [
            ("first", json!({"settled":true,"outcome":"unknown","exit_code":0})),
            ("second", json!({"complete":true,"settled":true,"exit_code":0,"outcome_unknown":true})),
        ] {
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'c','command_run','digest',?)",
                (request, receipt.to_string()))?;
        }
        let fail = || fail_parallel_claim_tx(db, "t", 1, "a", "worker_retry_limit");
        assert!(!fail()?);
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND request_key='second'",
            [json!({"settled":true,"exit_code":1}).to_string()])?;
        assert!(fail()?);
        assert!(!fail()?);
        Ok(())
    }).unwrap();
}

#[test]
fn lost_worker_retains_unknown_effects_for_coordinator_recovery() {
    for operation in ["outside_command", "outside_write"] {
        let (_p, s) = setup(1);
        s.write(|db| {
            running(db, 1, "n", "a", "x", "c")?;
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','action','c',?,'digest',?)",
                (
                    operation,
                    json!({"complete":false,"path":"src/lib.rs"}).to_string(),
                ),
            )?;
            record_attempt_ending_tx(
                db,
                "t",
                "a",
                "x",
                "service_restarted",
                "runtime_restart",
                &json!({"cause":"service_restarted"}),
            )?;
            Ok(())
        })
        .unwrap();
        retry(&s, "a", "x", 50.0).unwrap();
        assert!(events(&s, "ASSIGNMENT_RETRIED").is_empty());
        assert_eq!(events(&s, "WORKER_FAILED")[0]["reason"], "runtime_restart");
        assert_eq!(
            events(&s, "WORKER_FAILED")[0]["failure_class"],
            "runtime_restart"
        );
        if operation == "outside_command" {
            assert_eq!(
                s.write(|db| automatic::settle_unknown_effects_tx(db, "t"))
                    .unwrap_err()
                    .code(),
                "native_command_outcome_pending"
            );
        } else {
            let uncertainty = s
                .write(|db| automatic::settle_unknown_effects_tx(db, "t"))
                .unwrap();
            assert_eq!(uncertainty[0]["request"], "action");
            assert_eq!(uncertainty[0]["actor"], "c");
            assert_eq!(uncertainty[0]["operation"], "outside_write");
            assert_eq!(uncertainty[0]["path"], "src/lib.rs");
        }
    }
}

#[test]
fn classes_match_the_shared_contract() {
    for class in [
        "engine_failure",
        "transport_failure",
        "worker_lost",
        "authorization_loss",
        "capacity_unavailable",
        "owner_paused",
        "runtime_restart",
        "sandbox_unavailable",
        "verifier_environment",
    ] {
        assert!(infrastructure_class(class), "{class}");
    }
    for class in ["result_refused", "degenerate_turn", "indeterminate", ""] {
        assert!(!infrastructure_class(class), "{class}");
    }
    assert_eq!(node_base("_fix_2__review_2"), "_review_2");
    assert_eq!(node_base("_fix_x_y"), "_fix_x_y");
}

// ---- prior failed checks -------------------------------------------------------

fn bind_node(
    db: &Transaction<'_>,
    revision: i64,
    node: &str,
    assignment: &str,
    status: &str,
    checks: Value,
) -> CoreResult<()> {
    let channel = format!("ch-{assignment}");
    let attempt = format!("xa-{assignment}");
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref,result_json)
        VALUES ('t',?,?,'worker-qa-engineer','work','[]','[\"channels\"]','execution',?,?,?)",
        (revision,node,status,assignment,json!({"checks":checks}).to_string()))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-qa-engineer','ready','terminated',?,?,'1','now','now')",(assignment,&attempt,&channel,format!("engine-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now')",(&channel,assignment,&attempt))?;
    event_tx(
        db,
        "t",
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":assignment,"node":node,"revision":revision}),
    )?;
    Ok(())
}
fn command(
    db: &Transaction<'_>,
    assignment: &str,
    reference: &str,
    argv: Value,
    profile: &str,
    code: i64,
) -> CoreResult<()> {
    db.execute(
        "INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','bound',?)",
        (
            reference,
            format!("ch-{assignment}"),
            json!({"tool_call_ref":reference,"complete":true,"exit_code":code,"failure":Value::Null,
                "argv":argv,"cwd":"/mnt/Big_Storage/Web_Projects/Youtube_Channels","profile":profile,
                "revision_digest":"a".repeat(64)})
            .to_string(),
        ),
    )?;
    Ok(())
}
/// Youtube t_f2c20 node `confirm` (revision 3): a worker's own `python3 -c` probe
/// "no tracked changes since review" (`native-command:da5f1dfde6e993f5ee71b6b8`)
/// failed because the checkout held other files; it blocked completion through 22
/// returns to the coordinator and 9 continuations (23889-36662).
fn probe_fixture(db: &Transaction<'_>) -> CoreResult<()> {
    db.execute("UPDATE runtime_tasks SET revision=5", [])?;
    let probe = json!(["python3","-B","-I","-c","import subprocess, sys\nout = subprocess.run(['git', 'status', '--porcelain', '--', 'channels/life-is-broken'], capture_output=True, text=True).stdout.splitlines()\nsys.exit(1 if out else 0)\n"]);
    bind_node(
        db,
        3,
        "confirm",
        "confirm-3",
        "failed",
        json!([
        {"name":"entry gate","outcome":"passed","evidence_strength":"verified","tool_call_ref":"native-command:25c35e9a2025fddb0bdb0229"},
        {"name":"no tracked changes since review","outcome":"failed","evidence_strength":"verified","tool_call_ref":"native-command:da5f1dfde6e993f5ee71b6b8"}]),
    )?;
    command(
        db,
        "confirm-3",
        "native-command:da5f1dfde6e993f5ee71b6b8",
        probe,
        "read_only",
        1,
    )
}
fn verification() -> Value {
    json!({"revision_digest":"a".repeat(64),"checks":[]})
}

#[test]
fn a_later_pass_under_the_same_name_supersedes_an_earlier_revisions_failed_check() {
    let (_p, s) = setup(5);
    s.write(|db| {
        probe_fixture(db)?;
        bind_node(db,5,"recheck","recheck-5","completed",json!([{"name":"no tracked changes since review","outcome":"passed",
            "evidence_strength":"verified","tool_call_ref":"rerun","revision_digest":"a".repeat(64)}]))?;
        command(db, "recheck-5", "rerun", json!(["git","status","--porcelain","--","channels/life-is-broken/episodes"]), "read_only", 0)?;
        repair_checks::require_prior_worker_repairs(db, "t", 5, &verification())
    })
    .unwrap();
    assert!(events(&s, "PRIOR_WORKER_CHECK_DISCLOSED").is_empty());
}

/// The same argv in the same directory passing on another profile is the same intent.
#[test]
fn the_same_argv_and_directory_on_another_profile_supersedes_it() {
    let (_p, s) = setup(5);
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=5", [])?;
        bind_node(db,3,"build","build-3","failed",json!([{"name":"cargo tests","outcome":"failed","evidence_strength":"verified","tool_call_ref":"fail"}]))?;
        command(db, "build-3", "fail", json!(["cargo","test"]), "read_only", 101)?;
        bind_node(db,5,"repair","repair-5","completed",json!([{"name":"workspace tests","outcome":"passed",
            "evidence_strength":"verified","tool_call_ref":"pass","revision_digest":"a".repeat(64)}]))?;
        command(db, "repair-5", "pass", json!(["cargo","test"]), "development", 0)?;
        repair_checks::require_prior_worker_repairs(db, "t", 5, &verification())
    })
    .unwrap();
}

/// Without a superseding pass the coordinator is sent back once; after that one
/// continuation the failure is disclosed as an `unverified` runtime limit and
/// completion proceeds. It is never recorded as passed.
#[test]
fn an_unrepaired_prior_failure_is_disclosed_at_once_for_a_probe_and_after_one_continuation_otherwise(
) {
    for (probe, kind) in [(true, "probe"), (false, "project_check")] {
        let (_p, s) = setup(5);
        s.write(|db| {
            if probe {
                probe_fixture(db)?;
            } else {
                db.execute("UPDATE runtime_tasks SET revision=5", [])?;
                bind_node(db,3,"build","build-3","failed",json!([{"name":"cargo tests","outcome":"failed","evidence_strength":"verified","tool_call_ref":"fail"}]))?;
                command(db, "build-3", "fail", json!(["cargo","test","--workspace"]), "development", 101)?;
            }
            Ok(())
        })
        .unwrap();
        let first =
            s.write(|db| repair_checks::require_prior_worker_repairs(db, "t", 5, &verification()));
        if probe {
            // A worker's own probe from an earlier failed revision is disclosed at once.
            first.unwrap();
        } else {
            assert_eq!(
                first.unwrap_err().code(),
                "completion_unresolved_prior_worker_check"
            );
        }
        if !probe {
            s.write(|db| {
                event_tx(
                    db,
                    "t",
                    "RETURNED_TO_COORDINATOR",
                    json!({"reason":"unresolved_prior_worker_check"}),
                )?;
                repair_checks::require_prior_worker_repairs(db, "t", 5, &verification())
            })
            .unwrap();
        }
        let disclosed = events(&s, "PRIOR_WORKER_CHECK_DISCLOSED");
        assert_eq!(disclosed.len(), 1);
        let limit = &disclosed[0]["limits"][0];
        assert_eq!(limit["outcome"], "unverified");
        assert_eq!(limit["source"], "runtime");
        assert_eq!(limit["kind"], kind);
        assert_eq!(limit["revision"], 3);
        assert!(limit["blocker"]
            .as_str()
            .unwrap()
            .contains("never as passed"));
    }
}

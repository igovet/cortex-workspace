//! Restart streaks and persistent infrastructure failures of a worker node. A restart
//! was retried at once and never counted; a node whose infrastructure failure
//! persisted waited hourly forever without the owner being told. Both are bounded:
//! past the budget the runtime decides to keep retrying on a growing delay, and once a
//! bounded series of waits is used up it requests a grounded delivery decision.
//! The owner is never asked a process question.
mod support;
use cortex_core::{
    lifecycle::{event_tx, TaskMachine},
    ports::ProcessObservation,
    scheduler::retry::*,
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
fn running(
    db: &Transaction<'_>,
    node: &str,
    assignment: &str,
    attempt: &str,
    channel: &str,
) -> CoreResult<()> {
    let claimed = db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
        VALUES ('t',1,?,'worker-backend-dev','work','[]','[\".\"]','execution','running',?)
        ON CONFLICT(task_id,revision,node_id) DO UPDATE SET status='running',assignment_ref=excluded.assignment_ref
        WHERE status='pending' AND assignment_ref IS NULL AND result_json IS NULL",(node,assignment))?;
    assert_eq!(claimed, 1, "retry must reclaim its original pending node");
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-backend-dev','ready','terminated',?,?,1,'now','now')",(assignment,attempt,channel,format!("es-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now')",(channel,assignment,attempt))?;
    event_tx(
        db,
        "t",
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":assignment,"node":node,"revision":1}),
    )?;
    Ok(())
}
fn retry(s: &Store, assignment: &str, attempt: &str, now: f64) {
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
    .unwrap();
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
fn seed_retries(s: &Store, class: &str, count: usize) {
    s.write(|db| {
        for i in 0..count {
            event_tx(
                db,
                "t",
                "ASSIGNMENT_RETRIED",
                json!({"failed_at":10.0+i as f64,"failure_class":class,"node":"n","revision":1,
                "previous_assignment":format!("old-{i}"),"retry":i+1}),
            )?;
        }
        Ok(())
    })
    .unwrap();
}
/// Each retry reclaims the same node. Earlier attempts retain their own provisioning and event history.
fn lose_node(s: &Store, id: &str, class: &str, now: f64) {
    let (a, x, c) = (format!("a{id}"), format!("x{id}"), format!("c{id}"));
    s.write(|db| {
        running(db, "n", &a, &x, &c)?;
        record_attempt_ending_tx(db, "t", &a, &x, "ended", class, &json!({"cause":"ended"}))?;
        Ok(())
    })
    .unwrap();
    retry(s, &a, &x, now);
}
fn open_questions(s: &Store) -> Vec<(String, Value)> {
    s.read(|db| {
        Ok(db
            .prepare("SELECT id,options_json FROM pending_questions WHERE task_id='t' AND status='open' AND dedup_key LIKE 'runtime:infra:%' ORDER BY rowid")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap())))?
            .collect::<Result<Vec<_>, _>>()?)
    })
    .unwrap()
}

fn paused_reports(s: &Store) -> Vec<Value> {
    events(s, cortex_core::lifecycle::runtime_pause::EVENT)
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
fn resume(s: &Store) {
    s.write(|db| {
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
            [],
            |r| {
                Ok(cortex_core::ownership::OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        let version = cortex_core::lifecycle::domain::pause_version_tx(db, "t")?;
        cortex_core::lifecycle::domain::owner_pause_tx(db, "t", &owner, "resume", true, version)?;
        Ok(())
    })
    .unwrap();
}

/// Restarts are counted per node lineage since the task last made progress and
/// capped; past the cap the node waits on a growing delay, and a bounded series of
/// those waits leads to a delivery decision, never a process question.
#[test]
fn restart_retries_are_counted_capped_and_reset_by_progress() {
    let (_p, s) = setup();
    seed_retries(&s, "runtime_restart", 2);
    lose_node(&s, "1", "runtime_restart", 100.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["restart_retry"], 3, "{r}");
    assert_eq!(
        r["retry_not_before"],
        json!(100.0),
        "still at once under the cap"
    );
    assert!(r["infrastructure_wait"].is_null());
    assert!(open_questions(&s).is_empty());

    let (_p, s) = setup();
    seed_retries(&s, "runtime_restart", RESTART_RETRY_CAP);
    lose_node(&s, "1", "runtime_restart", 200.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["restart_retry"], json!(RESTART_RETRY_CAP + 1), "{r}");
    assert_eq!(r["infrastructure_wait"], true, "{r}");
    assert_eq!(
        r["retry_not_before"],
        json!(200.0 + INFRASTRUCTURE_WAIT_FIRST)
    );
    assert_eq!(events(&s, "LOOP_BROKEN").len(), 1);
    assert!(open_questions(&s).is_empty());
    assert_eq!(events(&s, INFRASTRUCTURE_WAIT_DECIDED).len(), 1);
    assert_eq!(state(&s), "EXECUTING");
    for n in 0..RESTART_WAITS_BEFORE_PAUSE {
        lose_node(&s, &format!("w{n}"), "runtime_restart", 300.0 + n as f64);
    }
    assert!(open_questions(&s).is_empty());
    assert!(s.write(|db| route_exhausted_tx(db, "t")).unwrap());
    assert_eq!(state(&s), "WAITING_USER");
    let report = events(&s, "OWNER_ROUTING_QUESTION_REQUESTED")
        .pop()
        .unwrap();
    assert_eq!(report["facts"]["reason"], "runtime_restart");
    assert_eq!(report["facts"]["items"], json!(["n"]));

    // Progress of the task starts the count again.
    let (_p, s) = setup();
    seed_retries(&s, "runtime_restart", RESTART_RETRY_CAP);
    s.write(|db| {
        event_tx(
            db,
            "t",
            "TASK_PROGRESS",
            json!({"kind":"node_completed","node":"other"}),
        )
    })
    .unwrap();
    lose_node(&s, "1", "runtime_restart", 300.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["restart_retry"], 1, "{r}");
    assert_eq!(r["retry_not_before"], json!(300.0));
    assert!(open_questions(&s).is_empty());
}

/// Prior stores have a pause immediately after the exhausted retry and
/// retain a timer. Exercise Resume on that exact shape.
fn legacy_pause(s: &Store, node: &str) {
    use cortex_core::lifecycle::runtime_pause::{pause_tx, Report};
    s.write(|db| {
        db.execute("UPDATE runtime_events SET payload_json=json_set(json_remove(payload_json,'$.infrastructure_exhausted'),'$.infrastructure_wait',json('true'),'$.retry_not_before',?)
            WHERE id=(SELECT max(id) FROM runtime_events WHERE task_id='t' AND type='ASSIGNMENT_RETRIED')",
            [9000.0 + infrastructure_wait(INFRASTRUCTURE_WAITS_BEFORE_PAUSE)])?;
        pause_tx(db, "t", Report {
            situation:"worker_infrastructure".into(), reason:"worker_lost".into(),
            node:"n".into(), tried: vec!["automatic retries".into(), "waits".into()],
            blocked:"worker lost".into(), evidence:json!({"node_id":node}),
        })?;
        Ok(())
    }).unwrap();
}

#[test]
fn infrastructure_exhaustion_routes_once_after_independent_work() {
    use cortex_core::scheduler::{policy::NativePolicy, SchedulingPolicy};
    let (_p, s) = setup();
    seed_retries(&s, "worker_lost", INFRASTRUCTURE_RETRY_CAP);
    lose_node(&s, "1", "worker_lost", 1000.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["infrastructure_wait"], true);
    assert!(open_questions(&s).is_empty());
    let decided = events(&s, INFRASTRUCTURE_WAIT_DECIDED);
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decided_by"], "runtime");
    assert_eq!(decided[0]["decision"], "retry_on_growing_delay");
    for n in 2..=INFRASTRUCTURE_WAITS_BEFORE_PAUSE {
        lose_node(&s, &n.to_string(), "worker_lost", 1000.0 + 500.0 * n as f64);
        assert_eq!(state(&s), "EXECUTING", "wait {n} still retries");
    }
    lose_node(&s, "last", "worker_lost", 9000.0);
    assert_eq!(state(&s), "EXECUTING");
    assert!(paused_reports(&s).is_empty());
    assert!(open_questions(&s).is_empty());
    s.write(|db| {
        assert!(!NativePolicy::default().may_claim(db, "t", "n")?);
        node(db, 1, "other", "pending");
        assert!(!route_exhausted_tx(db, "t")?, "a ready sibling must run first");
        running(
            db,
            "other",
            "other-worker",
            "other-attempt",
            "other-channel",
        )?;
        assert!(!route_exhausted_tx(db, "t")?);
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE node_id='other'",
            [],
        )?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','action','c','command_run','digest','{}')", [])?;
        assert!(!route_exhausted_tx(db, "t")?);
        db.execute("UPDATE runtime_requests SET result_json='{\"complete\":true}' WHERE task_id='t' AND request_key='action'", [])?;
        assert!(route_exhausted_tx(db, "t")?);
        assert!(!route_exhausted_tx(db, "t")?);
        assert!(db.query_row(
            "SELECT result_json='{}' FROM runtime_nodes WHERE node_id='other'",
            [],
            |row| row.get::<_, bool>(0)
        )?);
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "WAITING_USER");
    let decisions = events(&s, "OWNER_ROUTING_QUESTION_REQUESTED");
    assert_eq!(decisions.len(), 1);
    let request = &decisions[0];
    assert_eq!(request["kind"], "technical_delivery_scope");
    assert_eq!(request["facts"]["details"]["node_id"], "n");
    assert_eq!(
        request["facts"]["details"]["undelivered"][0]["statement"],
        "work"
    );
    assert_eq!(request["facts"]["reason"], "worker_lost");
    assert_eq!(request["facts"]["tried"].as_array().unwrap().len(), 2);
    assert_eq!(request["retry"], true);
    assert!(events(&s, "USER_QUESTION_REQUESTED").is_empty());
}

#[test]
fn legacy_infrastructure_pause_can_still_resume() {
    let (_p, s) = setup();
    seed_retries(
        &s,
        "worker_lost",
        INFRASTRUCTURE_RETRY_CAP + INFRASTRUCTURE_WAITS_BEFORE_PAUSE,
    );
    lose_node(&s, "last", "worker_lost", 9000.0);
    legacy_pause(&s, "n");
    assert!(!s.write(|db| route_exhausted_tx(db, "t")).unwrap());
    // Resume restores the task and starts a fresh infrastructure budget.
    resume(&s);
    assert_eq!(state(&s), "EXECUTING");
    lose_node(&s, "after", "worker_lost", 20000.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["lineage_infrastructure_retry"], 1, "{r}");
    assert!(r["infrastructure_wait"].is_null());
    assert_eq!(state(&s), "EXECUTING");
}

#[test]
fn resume_clears_only_the_exhausted_nodes_timer() {
    let (_p, s) = setup();
    seed_retries(
        &s,
        "worker_lost",
        INFRASTRUCTURE_RETRY_CAP + INFRASTRUCTURE_WAITS_BEFORE_PAUSE,
    );
    s.write(|db| {
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'sibling','worker-backend-dev','work','[]','[]','execution','pending',NULL,NULL)",
            [],
        )?;
        event_tx(
            db,
            "t",
            "ASSIGNMENT_RETRIED",
            json!({"revision":1,"node":"sibling","retry_not_before":15000.0}),
        )?;
        Ok(())
    })
    .unwrap();
    lose_node(&s, "last", "worker_lost", 9000.0);
    legacy_pause(&s, "n");
    assert_eq!(state(&s), "PAUSED");
    let deadline = || {
        s.read(|db| {
            cortex_core::scheduler::policy::ready_retry_deadline_tx(db, "t", 1, "execution", 9001.0)
        })
        .unwrap()
    };
    assert_eq!(
        deadline(),
        Some(9000.0 + infrastructure_wait(INFRASTRUCTURE_WAITS_BEFORE_PAUSE))
    );
    resume(&s);
    assert_eq!(state(&s), "EXECUTING");
    assert_eq!(deadline(), Some(15000.0));
}

#[test]
fn resume_identifies_the_exact_fix_node_even_for_legacy_pause_reports() {
    for legacy in [false, true] {
        let (_p, s) = setup();
        seed_retries(
            &s,
            "worker_lost",
            INFRASTRUCTURE_RETRY_CAP + INFRASTRUCTURE_WAITS_BEFORE_PAUSE,
        );
        s.write(|db| {
            // Both nodes share lineage n. Its original timer is unrelated.
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','work','[]','[]','execution','pending',NULL,NULL)",
                [],
            )?;
            event_tx(
                db,
                "t",
                "ASSIGNMENT_RETRIED",
                json!({"revision":1,"node":"n","retry_not_before":15000.0}),
            )?;
            running(db, "_fix_1_n", "a", "x", "c")?;
            Ok(())
        })
        .unwrap();
        retry(&s, "a", "x", 9000.0);
        legacy_pause(&s, "_fix_1_n");
        assert_eq!(state(&s), "PAUSED");
        let report = paused_reports(&s).pop().unwrap();
        assert_eq!(report["node"], "n");
        assert_eq!(report["evidence"]["node_id"], "_fix_1_n");
        if legacy {
            s.write(|db| {
                db.execute(
                    "UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.evidence.node_id')
                     WHERE task_id='t' AND type='TASK_PAUSED_BY_RUNTIME'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        }
        resume(&s);
        let deadline = s
            .read(|db| {
                cortex_core::scheduler::policy::ready_retry_deadline_tx(
                    db,
                    "t",
                    1,
                    "execution",
                    9001.0,
                )
            })
            .unwrap();
        assert_eq!(deadline, Some(15000.0), "legacy={legacy}");
    }
}

/// A stopped service records the engine session each running worker held, and the
/// retry reports that session as saved (resumable by `session/load` where the engine
/// advertises it) instead of the fixed `absent` it used to claim.
#[test]
fn a_stop_records_the_held_engine_session_and_the_retry_reports_it_saved() {
    let (_p, s) = setup();
    s.write(|db| {
        running(db, "n", "a1", "x1", "c1")?;
        event_tx(
            db,
            "t",
            "NATIVE_SESSION_CONFIGURED",
            json!({"assignment":"a1","session":"sess-1","engine":"codex","model":"m"}),
        )?;
        cortex_core::worker_checkpoint::record_changes_tx(
            db,
            "t",
            1,
            "n",
            "a1",
            std::path::Path::new("/nonexistent-checkout"),
            "service_stop",
        )?;
        record_attempt_ending_tx(
            db,
            "t",
            "a1",
            "x1",
            "native_service_stopped",
            "runtime_restart",
            &json!({"cause":"native_service_stopped"}),
        )?;
        Ok(())
    })
    .unwrap();
    let checkpoint = events(&s, "ASSIGNMENT_CHECKPOINT_RECORDED").pop().unwrap();
    assert_eq!(checkpoint["engine_session"], "sess-1");
    retry(&s, "a1", "x1", 10.0);
    let retried = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(retried["observed_session"], "saved", "{retried}");

    // A lost attempt that never recorded a session stays `absent`.
    let (_p, s) = setup();
    lose_node(&s, "1", "worker_lost", 10.0);
    let retried = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(retried["observed_session"], "absent");
}

fn node(db: &Transaction<'_>, revision: i64, id: &str, status: &str) {
    db.execute(
        "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
         VALUES ('t',?,?,'worker-backend-dev','work','[]','[\".\"]','execution',?)",
        (revision, id, status),
    )
    .unwrap();
}
/// An open runtime question an earlier version raised (`runtime:infra:` key): stores
/// may still hold them, and the runtime still withdraws them when they go stale.
fn ask(s: &Store, node_id: &str, class: &str) -> String {
    let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
    s.write(|db| {
        let revision: i64 = db.query_row("SELECT revision FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
        db.execute(
            "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
             VALUES (?,'t',?,'Legacy question','[]','open','now')",
            (&id, format!("{INFRASTRUCTURE_QUESTION_PREFIX}{class}:{node_id}:{id}")),
        )?;
        let legacy = json!({"question_id":id,"question":"Legacy question",
            "revision":revision,"asked_by":"runtime","runtime_infra":{"node":node_id,"class":class}});
        db.execute(
            "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
             VALUES ('t','USER_QUESTION_REQUESTED','runtime',?,?)",
            (legacy.to_string(), cortex_core::now()),
        )?;
        Ok(())
    })
    .unwrap();
    id
}
fn status(s: &Store, id: &str) -> String {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT status FROM pending_questions WHERE id=?",
            [id],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

/// A runtime question about a plan revision that a later plan superseded is withdrawn
/// by the plan acceptance itself, with a recorded reason.
#[test]
fn a_superseded_revision_withdraws_its_runtime_question() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, 1, "settings_client_contract", "pending");
        Ok(())
    })
    .unwrap();
    let id = ask(&s, "settings_client_contract", "dependency_no_progress");
    assert_eq!(status(&s, &id), "open");
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2", [])?;
        node(db, 2, "other", "pending");
        event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":2}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(status(&s, &id), "superseded");
    let e = events(&s, "RUNTIME_QUESTION_WITHDRAWN");
    assert_eq!(
        (e[0]["question_id"].as_str(), e[0]["reason"].as_str()),
        (Some(id.as_str()), Some("plan_superseded"))
    );
}

/// In the same revision the question stays while its node is unfinished and goes when the
/// node completes; a task-wide stall question goes when the task makes progress.
#[test]
fn a_cleared_condition_withdraws_its_runtime_question() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, 1, "a", "pending");
        Ok(())
    })
    .unwrap();
    let node_q = ask(&s, "a", "dependency_no_progress");
    s.write(|db| {
        event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        status(&s, &node_q),
        "open",
        "progress elsewhere does not clear a node's question"
    );
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE node_id='a'",
            [],
        )?;
        event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(status(&s, &node_q), "superseded");
    let task_q = ask(&s, "", "stall");
    s.write(|db| {
        event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(status(&s, &task_q), "superseded");
}

/// A store that already holds a stale question (an earlier run) is repaired by the
/// startup pass; a current question is kept.
#[test]
fn the_startup_pass_withdraws_questions_left_stale_in_a_store() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, 1, "gone", "pending");
        Ok(())
    })
    .unwrap();
    let stale = ask(&s, "gone", "dependency_no_progress");
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=3", [])?;
        node(db, 3, "live", "pending");
        Ok(())
    })
    .unwrap();
    assert_eq!(
        status(&s, &stale),
        "open",
        "no hook fired: the store is stale"
    );
    let current = ask(&s, "live", "dependency_no_progress");
    let n = s
        .write(|db| cortex_core::lifecycle::stale_questions::withdraw_stale_all_tx(db))
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(status(&s, &stale), "superseded");
    assert_eq!(status(&s, &current), "open");
}

/// Waiting for engine capacity is a process matter: past the budget the node keeps
/// waiting on the growing delay and the runtime records that decision once, without
/// an owner question.
#[test]
fn waiting_for_capacity_is_decided_by_the_runtime_without_an_owner_question() {
    let (_p, s) = setup();
    s.write(|db| {
        for i in 0..INFRASTRUCTURE_RETRY_CAP {
            event_tx(
                db,
                "t",
                "ASSIGNMENT_RETRIED",
                json!({"failure_class":"capacity_unavailable","route_failure":true,
                "node":"n","revision":1,"previous_assignment":format!("seed-{i}"),"retry":i+1}),
            )?;
        }
        Ok(())
    })
    .unwrap();
    lose_node(&s, "1", "capacity_unavailable", 1000.0);
    let r = events(&s, "ASSIGNMENT_RETRIED").pop().unwrap();
    assert_eq!(r["infrastructure_wait"], true, "{r}");
    assert!(open_questions(&s).is_empty());
    lose_node(&s, "2", "capacity_unavailable", 2000.0);
    assert!(open_questions(&s).is_empty());
    let decided = events(&s, CAPACITY_WAIT_DECIDED);
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decision"], "keep_waiting");
}

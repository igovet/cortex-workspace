//! A parked external-job watch on a disposable format-12 store: the node holds no live
//! session, the scheduler holds it, no ordinary retry is counted, the watch survives a
//! reopen, and a decisive observation releases the node into a fresh attempt that carries
//! the retained observation.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{waits::*, TaskMachine},
    ownership::OwnerEpoch,
    ports::ProcessObservation,
    scheduler::{retry::*, *},
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::Value;
use support::*;

struct Allow;
impl SchedulingPolicy for Allow {
    fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }
}

fn setup() -> (Project, Store, OwnerEpoch) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
            VALUES ('t',1,'job','worker-backend-dev','objective','[]','[\"src\"]','execution','pending')", [])?;
        Ok(())
    })
    .unwrap();
    (p, s, o)
}

fn wait(db: &Transaction<'_>) -> Value {
    projection_tx(db, "t")
        .unwrap()
        .into_iter()
        .rev()
        .find(|w| w["kind"] == "external_job")
        .unwrap()
}

fn observe(db: &Transaction<'_>, state: &str) -> Option<Value> {
    let current = wait(db);
    observe_external_job_tx(
        db,
        "t",
        current["assignment_ref"].as_str().unwrap(),
        current["wait_id"].as_str().unwrap(),
        external_job_probe_version(&current).unwrap(),
        state,
        Some("probe"),
    )
    .unwrap()
}

fn count(db: &Transaction<'_>, kind: &str) -> i64 {
    db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
        [kind],
        |r| r.get(0),
    )
    .unwrap()
}

/// A watch opened by a live worker; its process is settled afterwards. Returns the first
/// assignment, its channel and its capacity reservation.
fn open_watch(db: &Transaction<'_>, owner: &OwnerEpoch) -> CoreResult<(String, String, String)> {
    let assignment = claim_ready_tx(db, "t", owner, "native-host", &Allow)?
        .pop()
        .unwrap();
    let worker = channels::issue_tx(
        db,
        "t",
        owner,
        Principal::Worker {
            assignment: &assignment,
        },
    )?;
    channels::bind_session_tx(db, &worker, "worker-session")?;
    let i = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
    let reservation = reserve_tx(
        db,
        &Reservation {
            task: "t",
            connection: "engine",
            assignment: Some(&assignment),
            attempt: &i.attempt,
            kind: ReservationKind::Worker,
            connection_limit: 1,
        },
    )?
    .unwrap();
    let reply = request_external_job_watch_tx(
        db,
        &i,
        &worker.channel_id,
        "worker-session",
        "ci/status.json",
        "run-1",
        "watch",
        EXTERNAL_JOB_WATCH_DEFAULT_SECONDS,
        external_job_watch::DEFAULT_STALE_AFTER_SECONDS,
        "/project",
    )?;
    assert_eq!(reply["state"], "waiting");
    assert_eq!(reply["watch"], true);
    Ok((assignment, worker.channel_id, reservation))
}

#[test]
fn a_signalled_dependency_blocks_parking_but_keeps_its_checkpoint() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let assignment = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?
                .pop()
                .unwrap();
            let worker = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::Worker {
                    assignment: &assignment,
                },
            )?;
            channels::bind_session_tx(db, &worker, "session")?;
            let i = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
            let signal = dependency::request(
                db,
                &i,
                &worker.channel_id,
                &serde_json::json!({
                    "request_key":"signal","completed_work":"Read the caller",
                    "needed_result":"API schema","blocker_evidence":"Schema is absent",
                    "verification":"Check the schema version","next_action":"Use schema v2"
                }),
            )?;
            let refused = request_external_job_watch_tx(
                db,
                &i,
                &worker.channel_id,
                "session",
                "ci/status.json",
                "run-1",
                "watch",
                EXTERNAL_JOB_WATCH_DEFAULT_SECONDS,
                external_job_watch::DEFAULT_STALE_AFTER_SECONDS,
                "/project",
            )
            .unwrap_err();
            assert_eq!(refused.code(), "worker_dependency_result_pending");
            assert_eq!(projection_tx(db, "t")?.len(), 1);
            assert_eq!(
                dependency::pending(db, "t")?.unwrap()["wait_id"],
                signal["wait_id"]
            );
            dependency::checkpoint(
                db,
                &i,
                &worker.channel_id,
                &serde_json::json!({
                    "request_key":"checkpoint","wait_id":signal["wait_id"],
                    "completed_work":"Read both callers","next_action":"Use schema v2"
                }),
            )?;
            assert_eq!(
                current_tx(db, "t", &assignment)?.unwrap()["status"],
                "checkpoint"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_watch_parks_the_node_without_a_retry_and_a_terminal_status_releases_a_fresh_attempt() {
    let (project, store, owner) = setup();
    let (first, channel, reservation) = store
        .write(|db| {
            let opened = open_watch(db, &owner)?;
            // The engine process is still alive: the node is not parked yet.
            external_job_watch::park_settled(db, "t", None)?;
            assert_eq!(wait(db)["status"], "open");
            Ok(opened)
        })
        .unwrap();
    store
        .write(|db| {
            channels::revoke_tx(db, &channel)?;
            assert!(settle_tx(
                db,
                &reservation,
                ProcessObservation::ConfirmedExited
            )?);
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel],
            )?;
            external_job_watch::park_settled(db, "t", None)?;
            let parked = wait(db);
            assert_eq!(parked["status"], "watching");
            let (status, assignment): (String, Option<String>) = db.query_row(
                "SELECT status,assignment_ref FROM runtime_nodes WHERE node_id='job'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((status.as_str(), assignment), ("pending", None));
            // Parked, not lost: no ordinary retry is counted, the slot is free, and the
            // scheduler holds the node.
            assert_eq!(ordinary_retries_used(db, "t", "job", 1)?, 0);
            assert_eq!(count(db, "EXTERNAL_JOB_WATCH_PARKED"), 1);
            assert!(worker_capacity_available(db, "t", "engine", 1)?);
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            assert!(external_job_watch::parked(db, "t")?);
            // A second settle pass changes nothing.
            external_job_watch::park_settled(db, "t", None)?;
            assert_eq!(count(db, "EXTERNAL_JOB_WATCH_PARKED"), 1);
            Ok(())
        })
        .unwrap();
    drop(store);

    // The parked watch survives a restart and is still due for the runtime prober.
    let store = project.open();
    store
        .write(|db| {
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            let now = chrono::Utc::now().timestamp_millis();
            let (due, _) = external_job_watch::due_probes(db, "t", now + 1_000)?;
            assert_eq!(due.len(), 1);
            assert_eq!(due[0]["probe_root"], "/project");
            // Unconfirmed, then confirmed running: still held, no wake.
            assert_eq!(observe(db, "pending").unwrap()["status"], "watching");
            assert_eq!(observe(db, "running").unwrap()["status"], "watching");
            let (due, next) = external_job_watch::due_probes(db, "t", now + 1_000)?;
            assert!(due.is_empty() && next.is_some());
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            // A terminal record releases the node.
            let woken = observe(db, "success").unwrap();
            assert_eq!(woken["status"], "woken");
            assert_eq!(woken["external_job_outcome"]["state"], "success");
            assert!(!external_job_watch::parked(db, "t")?);
            let resumed = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
            assert_eq!(resumed.len(), 1);
            assert_ne!(resumed[0], first);
            let brief = external_job_watch::continuation(db, "t", 1, "job", &resumed[0])?.unwrap();
            assert_eq!(brief["outcome"]["state"], "success");
            assert_eq!(brief["job"]["run_id"], "run-1");
            assert_eq!(wait(db)["status"], "continued");
            assert_eq!(ordinary_retries_used(db, "t", "job", 1)?, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_changed_status_wakes_a_parked_watch_and_a_replan_retires_it() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let (_, channel, reservation) = open_watch(db, &owner)?;
            channels::revoke_tx(db, &channel)?;
            settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel],
            )?;
            external_job_watch::park_settled(db, "t", None)?;
            assert_eq!(observe(db, "running").unwrap()["status"], "watching");
            let woken = observe(db, "pending").unwrap();
            assert_eq!(woken["status"], "woken");
            assert_eq!(woken["external_job_outcome"]["state"], "changed");
            Ok(())
        })
        .unwrap();
    // A plan revision change retires a watch of the older revision instead of leaving the
    // node held.
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let (_, channel, reservation) = open_watch(db, &owner)?;
            channels::revoke_tx(db, &channel)?;
            settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel],
            )?;
            external_job_watch::park_settled(db, "t", None)?;
            assert!(external_job_watch::parked(db, "t")?);
            db.execute("UPDATE runtime_tasks SET revision=2", [])?;
            assert!(external_job_watch::has_stale(db, "t")?);
            assert_eq!(external_job_watch::retire_stale_tx(db, "t")?, 1);
            assert_eq!(wait(db)["status"], "cancelled");
            assert!(!external_job_watch::has_stale(db, "t")?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn owner_stop_cancels_a_parked_watch() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let (_, channel, reservation) = open_watch(db, &owner)?;
            channels::revoke_tx(db, &channel)?;
            settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel],
            )?;
            external_job_watch::park_settled(db, "t", None)?;
            cancel_tx(db, "t", None, "owner_cancelled", "cancelled")?;
            assert_eq!(wait(db)["status"], "cancelled");
            assert!(!external_job_watch::parked(db, "t")?);
            Ok(())
        })
        .unwrap();
}

fn observe_source(db: &Transaction<'_>, state: &str, source_ms: Option<i64>) -> Option<Value> {
    let current = wait(db);
    observe_external_job_source_tx(
        db,
        "t",
        current["assignment_ref"].as_str().unwrap(),
        current["wait_id"].as_str().unwrap(),
        external_job_probe_version(&current).unwrap(),
        state,
        None,
        source_ms,
    )
    .unwrap()
}

/// Parks a fresh watch whose parking time lies `parked_ago_ms` in the past.
fn park(db: &Transaction<'_>, owner: &OwnerEpoch, parked_ago_ms: i64) -> CoreResult<()> {
    let (_, channel, reservation) = open_watch(db, owner)?;
    channels::revoke_tx(db, &channel)?;
    settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel],
    )?;
    external_job_watch::park_settled(db, "t", None)?;
    let mut parked = wait(db);
    assert_eq!(parked["status"], "watching");
    parked["parked_at_ms"] =
        serde_json::json!(chrono::Utc::now().timestamp_millis() - parked_ago_ms);
    db.execute(
        "UPDATE runtime_events SET payload_json=? WHERE id=?",
        (parked.to_string(), parked["event_id"].as_i64().unwrap()),
    )?;
    Ok(())
}

const MINUTE: i64 = 60_000;

#[test]
fn a_fresh_running_source_keeps_the_watch_parked() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            park(db, &owner, 60 * MINUTE)?;
            let now = chrono::Utc::now().timestamp_millis();
            let held = observe_source(db, "running", Some(now - 2 * MINUTE)).unwrap();
            assert_eq!(held["status"], "watching");
            assert_eq!(count(db, external_job_watch::STALE_EVENT), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_stale_running_source_wakes_the_watch_with_status_stale_and_a_terminal_status_still_wakes() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            // The monitor stopped writing 15 minutes ago while its last record said running.
            park(db, &owner, 20 * MINUTE)?;
            let now = chrono::Utc::now().timestamp_millis();
            let woken = observe_source(db, "running", Some(now - 15 * MINUTE)).unwrap();
            assert_eq!(woken["status"], "woken");
            let outcome = &woken["external_job_outcome"];
            assert_eq!(outcome["state"], "stale");
            assert_eq!(outcome["reason"], "status_stale");
            assert_eq!(outcome["stale_wakes"], 1);
            assert_eq!(count(db, external_job_watch::STALE_EVENT), 1);
            assert_eq!(count(db, "EXTERNAL_JOB_WATCH_WOKEN"), 1);
            let resumed = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
            assert_eq!(resumed.len(), 1);
            let brief = external_job_watch::continuation(db, "t", 1, "job", &resumed[0])?.unwrap();
            assert_eq!(brief["outcome"]["reason"], "status_stale");
            Ok(())
        })
        .unwrap();
    // A terminal record wakes as before, even from an old source.
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            park(db, &owner, 20 * MINUTE)?;
            let now = chrono::Utc::now().timestamp_millis();
            let woken = observe_source(db, "success", Some(now - 15 * MINUTE)).unwrap();
            assert_eq!(woken["status"], "woken");
            assert_eq!(woken["external_job_outcome"]["state"], "success");
            assert_eq!(count(db, external_job_watch::STALE_EVENT), 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn repeated_stale_wakes_switch_to_polling_until_a_change_or_deadline() {
    for (probe, expected) in [
        ("success", "success"),
        ("pending", "changed"),
        ("error", "error"),
        ("deadline", "deadline"),
    ] {
        let (_project, store, owner) = setup();
        store
            .write(|db| {
                for wake in 1..=3_i64 {
                    // The limit doubles per consecutive stale wake and counts from the new
                    // parking, so a renewed watch on the same dead source does not wake at once.
                    let limit = (10 * MINUTE) << (wake - 1);
                    park(db, &owner, limit - 2 * MINUTE)?;
                    let source = Some(chrono::Utc::now().timestamp_millis() - 600 * MINUTE);
                    let held = observe_source(db, "running", source).unwrap();
                    assert_eq!(held["status"], "watching", "wake {wake}");
                    park_ago(db, limit + MINUTE)?;
                    let woken = observe_source(db, "running", source).unwrap();
                    assert_eq!(woken["status"], "woken", "wake {wake}");
                    assert_eq!(woken["external_job_outcome"]["stale_wakes"], wake);
                    assert_eq!(woken["external_job_outcome"]["stale_after_ms"], limit);
                }
                park(db, &owner, 200 * MINUTE)?;
                let now = chrono::Utc::now().timestamp_millis();
                let source = Some(now - 600 * MINUTE);
                // The same running status can become stale without changing its bytes.
                let initial = observe_source(db, "running", Some(now)).unwrap();
                let held = observe_source(db, "running", source).unwrap();
                assert_eq!(held["status"], "watching");
                assert_eq!(held["stale_polling"], true);
                assert_eq!(held["deadline_ms"], initial["deadline_ms"]);
                let at = held["next_probe_ms"].as_i64().unwrap();
                assert_eq!(at, held["last_observation"]["observed_at_ms"].as_i64().unwrap() + MINUTE);
                assert_eq!(external_job_watch::due_probes(db, "t", at - 1)?.1, Some(at));
                assert_eq!(external_job_watch::due_probes(db, "t", at)?.0.len(), 1);
                let repeated = observe_source(db, "running", source).unwrap();
                assert_eq!(repeated["status"], "watching");
                assert_eq!(repeated["deadline_ms"], initial["deadline_ms"]);
                assert_eq!(repeated["event_id"], held["event_id"]);
                assert_eq!(count(db, "EXTERNAL_JOB_WATCH_POLLING"), 1);
                assert_eq!(count(db, "TASK_PAUSED_BY_RUNTIME"), 0);
                assert_eq!(count(db, external_job_watch::STALE_EVENT), 3);
                assert_eq!(count(db, "EXTERNAL_JOB_WATCH_WOKEN"), 3);
                assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
                if probe == "deadline" {
                    db.execute(
                        "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.deadline_ms',?1) WHERE id=?2",
                        (now - 1, held["event_id"].as_i64().unwrap()),
                    )?;
                }
                let woken = observe_source(db, probe, source).unwrap();
                assert_eq!(woken["status"], "woken");
                assert_eq!(woken["external_job_outcome"]["state"], expected);
                assert_eq!(count(db, "EXTERNAL_JOB_WATCH_WOKEN"), 4);
                assert!(observe_source(db, probe, source).is_none());
                Ok(())
            })
            .unwrap();
    }
}

/// Moves the current watch's parking time `ago_ms` into the past.
fn park_ago(db: &Transaction<'_>, ago_ms: i64) -> CoreResult<()> {
    let mut parked = wait(db);
    parked["parked_at_ms"] = serde_json::json!(chrono::Utc::now().timestamp_millis() - ago_ms);
    db.execute(
        "UPDATE runtime_events SET payload_json=? WHERE id=?",
        (parked.to_string(), parked["event_id"].as_i64().unwrap()),
    )?;
    Ok(())
}

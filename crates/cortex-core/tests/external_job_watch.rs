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
    let worker = channels::issue_tx(db, "t", owner, Principal::Worker { assignment: &assignment })?;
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
        "/project",
    )?;
    assert_eq!(reply["state"], "waiting");
    assert_eq!(reply["watch"], true);
    Ok((assignment, worker.channel_id, reservation))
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
            assert!(settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?);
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
            let brief =
                external_job_watch::continuation(db, "t", 1, "job", &resumed[0])?.unwrap();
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

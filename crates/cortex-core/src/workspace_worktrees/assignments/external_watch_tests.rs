// Included in assignments::tests. Park a real assignment copy using the
// worker channel and the scheduler's settled capacity reservation.
struct WatchHost;

impl crate::scheduler::SchedulingPolicy for WatchHost {
    fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }

    fn supports_assignment_worktrees(&self) -> bool {
        true
    }
}

const WATCH_RUNNING: &str = r#"{"run_id":"build","status":"running"}"#;
const WATCH_DONE: &str = r#"{"run_id":"build","status":"success"}"#;

fn parked_watch_copy(fixture: &Fixture) -> (Store, ownership::OwnerEpoch, ExecutionCheckout) {
    use crate::{channels, lifecycle::waits, ports::ProcessObservation, scheduler};

    let (store, trees, owner) = setup(fixture);
    let root = store.key().checkout_root();
    fs::write(root.join("status.json"), WATCH_RUNNING).unwrap();
    git(root, &["add", "status.json"]);
    git(root, &["commit", "-qm", "Job status"]);
    store
        .write(|db| {
            db.execute("DELETE FROM runtime_nodes WHERE node_id='second'", [])?;
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_CREATED",
                json!({"revision":1,"node":"first","assignment_ref":"a1"}),
            )?;
            Ok(())
        })
        .unwrap();
    select_ordinary(&store, &["a1"]);
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(copy.path().join("alpha.txt"), "pending work\n").unwrap();
    store
        .write(|db| {
            let worker = channels::issue_tx(
                db,
                "fixture",
                &owner,
                channels::Principal::Worker { assignment: "a1" },
            )?;
            channels::bind_session_tx(db, &worker, "watch-session")?;
            let identity = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
            let reservation = scheduler::reserve_tx(
                db,
                &scheduler::Reservation {
                    task: "fixture",
                    connection: "engine",
                    assignment: Some("a1"),
                    attempt: &identity.attempt,
                    kind: scheduler::ReservationKind::Worker,
                    connection_limit: 1,
                },
            )?
            .unwrap();
            waits::request_external_job_watch_tx(
                db,
                &identity,
                &worker.channel_id,
                "watch-session",
                "status.json",
                "build",
                "watch",
                900,
                600,
                copy.path().to_str().unwrap(),
            )?;
            channels::revoke_tx(db, &worker.channel_id)?;
            scheduler::settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&worker.channel_id],
            )?;
            waits::external_job_watch::park_settled(db, "fixture", Some(&worker.channel_id))?;
            assert!(waits::external_job_watch::parked(db, "fixture")?);
            assert!(
                scheduler::claim_ready_tx(db, "fixture", &owner, "native", &WatchHost)?.is_empty()
            );
            Ok(())
        })
        .unwrap();
    (store, owner, copy)
}

fn wake_watch_copy(store: &Store, status: Option<(u32, String)>) {
    use crate::lifecycle::waits;

    store
        .write(|db| {
            let wait = waits::projection_tx(db, "fixture")?.pop().unwrap();
            let probe = waits::external_job_probe_version(&wait)?;
            let state = if status.is_some() { "success" } else { "error" };
            let woken = waits::observe_external_job_probe_tx(
                db,
                "fixture",
                "a1",
                wait["wait_id"].as_str().unwrap(),
                probe,
                state,
                None,
                None,
                status,
            )?
            .unwrap();
            assert_eq!(woken["status"], "woken");
            Ok(())
        })
        .unwrap();
}

#[test]
fn isolated_watch_rebinds_unchanged_checkout_after_reopen() {
    let fixture = Fixture::new();
    let (store, owner, copy) = parked_watch_copy(&fixture);
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    wake_watch_copy(&store, None);
    let claims =
        crate::scheduler::claim_ready(&store, "fixture", &owner, "native", &WatchHost).unwrap();
    assert_eq!(claims.len(), 1);
    let next = &claims[0];
    store
        .read(|db| {
            let bound = resolve_on(store.key(), db, "fixture", &owner, next)?.unwrap();
            assert_eq!(bound.path(), copy.path());
            let brief = crate::lifecycle::waits::external_job_watch::continuation(
                db, "fixture", 1, "first", next,
            )?
            .unwrap();
            assert_eq!(brief["outcome"]["state"], "error");
            Ok(())
        })
        .unwrap();
}

#[test]
fn cancelled_isolated_watch_releases_planning_and_preserves_pending_edits() {
    let fixture = Fixture::new();
    let (store, _, copy) = parked_watch_copy(&fixture);
    store
        .write(|db| {
            crate::lifecycle::waits::cancel_tx(db, "fixture", None, "replanning", "cancelled")?;
            crate::lifecycle::domain::cancel_nodes_tx(db, "fixture", crate::lifecycle::domain::CancellationCause::Replanning)?;
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='fixture'",
                [],
            )?;
            assert!(hold_submission_tx(db, "fixture")?.is_none());
            assert!(!unsettled(db, "fixture")?);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(copy.path().join("alpha.txt")).unwrap(),
        "pending work\n"
    );
    assert_eq!(
        fs::read_to_string(store.key().checkout_root().join("alpha.txt")).unwrap(),
        "base alpha\n"
    );
}

#[test]
fn isolated_watch_accepts_only_the_observed_status_update() {
    let fixture = Fixture::new();
    let (store, owner, copy) = parked_watch_copy(&fixture);
    let status = copy.path().join("status.json");
    let work = copy.path().join("alpha.txt");
    fs::write(&status, WATCH_DONE).unwrap();
    let mode = fs::metadata(&status).unwrap().permissions().mode() & 0o7777;
    wake_watch_copy(&store, Some((mode, crate::digest(WATCH_DONE.as_bytes()))));
    let claim =
        || crate::scheduler::claim_ready(&store, "fixture", &owner, "native", &WatchHost).unwrap();
    fs::write(&work, "drift\n").unwrap();
    assert!(claim().is_empty());
    fs::write(&work, "pending work\n").unwrap();
    fs::write(&status, WATCH_RUNNING).unwrap();
    assert!(claim().is_empty());
    fs::write(&status, WATCH_DONE).unwrap();
    git(copy.path(), &["add", "status.json"]);
    assert!(claim().is_empty());
    git(copy.path(), &["reset", "-q", "HEAD", "--", "status.json"]);
    let claims = claim();
    assert_eq!(claims.len(), 1);
    let launch = || {
        store.write(|db| {
            require_launch(
                db,
                "fixture",
                &owner,
                &claims[0],
                Some(&copy.worktree.as_ref().unwrap().id),
            )
        })
    };
    launch().unwrap();
    fs::write(&status, WATCH_RUNNING).unwrap();
    assert_eq!(
        launch().unwrap_err().code(),
        "assignment_worktree_outcome_unknown"
    );
}

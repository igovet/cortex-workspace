use super::*;
use std::time::Duration;

async fn poll_pending(mut wait: std::pin::Pin<&mut impl std::future::Future>) {
    std::future::poll_fn(|cx| {
        assert!(
            wait.as_mut().poll(cx).is_pending(),
            "the held step did not wait"
        );
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn retry_backoff_skips_manifest_scans_and_wakes_for_ready_work_or_cancel() {
    let root = std::env::temp_dir().join(format!("retry-wait-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    let deadline = cortex_core::scheduler::policy::NativePolicy::default().now_seconds + 60.0;
    let owner = runtime.host.executor.publication(move |store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create("retry", "Retry", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='retry'", [])?;
            db.execute_batch("INSERT INTO runtime_nodes VALUES
                ('retry',1,'later','worker-explorer','Later','[]','[]','execution','pending',NULL,NULL),
                ('retry',1,'sooner','worker-explorer','Sooner','[]','[]','execution','pending',NULL,NULL);")?;
            for (node, due) in [("later", deadline + 60.0), ("sooner", deadline)] {
                cortex_core::lifecycle::event_tx(db, "retry", "ASSIGNMENT_RETRIED",
                    json!({"revision":1,"node":node,"retry_not_before":due}))?;
            }
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    crate::native_effects::MANIFEST_OBSERVATIONS.scope(std::cell::Cell::new(0), async {
        let step = runtime.host.advance("retry".into(), owner.clone()).await.unwrap();
        assert_eq!(step["retryNotBefore"], json!(deadline));
        assert_eq!(step["assignments"], json!([]));
        let cancelled = async {
            let (cancel, receiver) = watch::channel(false);
            let driver = runtime.progress("retry", &owner, receiver);
            let request = async {
                tokio::time::sleep(Duration::from_millis(350)).await;
                assert_eq!(crate::native_effects::MANIFEST_OBSERVATIONS.with(std::cell::Cell::get), 0);
                cancel.send_replace(true);
            };
            let (result, ()) = tokio::join!(driver, request);
            result
        };
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), cancelled).await.unwrap()
                .unwrap_err().code(),
            "native_service_stopped"
        );
        let (cancel, receiver) = watch::channel(false);
        let driver = runtime.progress("retry", &owner, receiver);
        let new_work = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            runtime.host.executor.write(|db| {
                db.execute("INSERT INTO runtime_nodes VALUES
                    ('retry',1,'ready','worker-explorer','Ready','[]','[]','execution','pending',NULL,NULL)", [])?;
                Ok(())
            }).unwrap().await.unwrap().unwrap();
            runtime.wake.notify_waiters();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if runtime.host.executor.read(|db| {
                        Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events
                            WHERE task_id='retry' AND type='ASSIGNMENT_CREATED'
                              AND json_extract(payload_json,'$.node')='ready')",
                            [], |row| row.get::<_, bool>(0))?)
                    }).unwrap().await.unwrap().unwrap() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("ready sibling did not wake the retry wait");
            cancel.send_replace(true);
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(driver, new_work)
        }).await.expect("driver did not settle after the ready sibling was claimed");
        assert_eq!(crate::native_effects::MANIFEST_OBSERVATIONS.with(std::cell::Cell::get), 0);
    }).await;
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// A failed current worker owes a localized handoff while the only reason
/// nothing dispatches is an independent sibling's future retry deadline. The
/// retry-only idle path must serve that durable handoff before it sleeps on the
/// sibling timer: it used to fall straight through to the wait, so the
/// coordinator was not consulted until the backoff expired.
#[tokio::test]
async fn retry_wait_serves_the_owed_local_handoff_without_claiming_the_sibling() {
    let root = std::env::temp_dir().join(format!("retry-handoff-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    let now = cortex_core::scheduler::policy::NativePolicy::default().now_seconds;
    let deadline = now + 3600.0;
    let owner = runtime.host.executor.publication(move |store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create(
            "handoff",
            "Localized handoff on a retry-only wait",
            "owner",
        )?;
        store.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='handoff'",
                [],
            )?;
            db.execute_batch(
                "INSERT INTO runtime_nodes VALUES
                 ('handoff',1,'producer','worker-explorer','Produce','[]','[]','execution','failed','xa_producer',
                  '{\"blocker\":{\"kind\":\"other_role_work\",\"detail\":\"needs the backend role\"}}'),
                 ('handoff',1,'dependent','worker-general','Consume','[\"producer\"]','[]','execution','pending',NULL,NULL),
                 ('handoff',1,'sibling','worker-explorer','Independent','[]','[]','execution','pending',NULL,NULL);",
            )?;
            // The producer's exact failed assignment is work for another role, so
            // it is eligible for the localized handoff.
            cortex_core::lifecycle::event_tx(
                db,
                "handoff",
                "FAILURE_CLASSIFIED",
                json!({"class":"technical","rule":"blocker_other_role_work",
                    "detail":"needs the backend role","node":"producer","revision":1,
                    "assignment_ref":"xa_producer","obstacle":null}),
            )?;
            // The independent sibling is still inside its retry backoff.
            cortex_core::lifecycle::event_tx(
                db,
                "handoff",
                "ASSIGNMENT_RETRIED",
                json!({"revision":1,"node":"sibling","retry_not_before":deadline}),
            )?;
            Ok(())
        })?;
        Ok(owner)
    })
    .unwrap()
    .await
    .unwrap()
    .unwrap();
    // Real admission: nothing dispatches, so the next actor is the scheduler
    // waiting for the independent sibling's still-future retry deadline.
    let step = runtime
        .host
        .advance("handoff".into(), owner.clone())
        .await
        .unwrap();
    assert_eq!(step["assignments"], json!([]), "{step}");
    assert_eq!(step["retryNotBefore"], json!(deadline), "{step}");
    let trigger: i64 = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='handoff'
                   AND type='HANDOFF_COORDINATOR_REQUIRED'
                   AND json_extract(payload_json,'$.assignment_ref')='xa_producer'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trigger, 1, "the exact failed assignment owes one handoff");

    // The no-paid coordinator stub cannot provision a route, so serving the
    // handoff records the deterministic fallback. That durable event proves the
    // pump reached serve_handoff; without the repair the pump sleeps first and
    // no fallback ever appears while the sibling retry is still in the future.
    let (cancel, receiver) = watch::channel(false);
    let mut driver = Box::pin(runtime.progress("handoff", &owner, receiver));
    let served = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let count: i64 = runtime
                .host
                .executor
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='handoff'
                           AND type='HANDOFF_COORDINATOR_FALLBACK'
                           AND json_extract(payload_json,'$.assignment_ref')='xa_producer'",
                        [],
                        |row| row.get(0),
                    )?)
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            if count > 0 {
                return count;
            }
            tokio::select! {
                result = &mut driver => {
                    panic!("the pump ended before serving the owed handoff: {result:?}")
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("the retry-only wait did not serve the owed localized handoff");
    assert_eq!(served, 1);
    // The handoff branch must not claim the parked sibling before its deadline.
    let dispatched: i64 = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='handoff'
                   AND type='ASSIGNMENT_CREATED'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dispatched, 0, "the retry-only wait claimed a sibling early");
    // A second pass must not duplicate the handoff turn.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let fallbacks: i64 = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='handoff'
                   AND type='HANDOFF_COORDINATOR_FALLBACK'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fallbacks, 1,
        "the localized handoff was served more than once"
    );
    cancel.send_replace(true);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), &mut driver)
            .await
            .unwrap()
            .unwrap_err()
            .code(),
        "native_service_stopped"
    );
    drop(driver);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn driver_reconciliation_leaves_a_queued_control_lock_on_shutdown() {
    let root = std::env::temp_dir().join(format!("stop-controls-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let mut runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    Arc::get_mut(&mut runtime.host).unwrap().workspace_state = Some(root.clone());
    {
        // A job may be waiting for a prior control when shutdown takes over.
        let _controls = runtime.controls.lock().await;
        let mut reconcile = Box::pin(runtime.reconcile_after_merge_driver("t"));
        poll_pending(reconcile.as_mut()).await;
        runtime.stop.send_replace(true);
        tokio::time::timeout(Duration::from_millis(250), reconcile)
            .await
            .expect("reconciliation still needs the control lock after stop");
    }
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// A service stop never waits past its deadline for a job that does not end (a driver
/// mid-turn on an engine that never answers, a control that holds the lock): the job is
/// aborted, the stop-time checkpoint is still written, and no recovery job is admitted
/// once the stop began.
#[tokio::test]
async fn a_stop_bounds_jobs_that_never_end_and_admits_no_recovery() {
    let root = std::env::temp_dir().join(format!("stop-bound-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    let (dropped, observed) = tokio::sync::oneshot::channel::<()>();
    runtime
        .spawn_recovery(async move {
            let _dropped = dropped;
            std::future::pending::<()>().await;
        })
        .await;
    // A control that never releases its lock while the stop runs.
    let held = runtime.controls.lock().await;
    let started = tokio::time::Instant::now();
    let summary = runtime
        .shutdown_until(started + Duration::from_millis(2500))
        .await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(4), "stop took {took:?}");
    assert_eq!((summary.drained, summary.aborted), (0, 1), "{summary}");
    assert!(!summary.control_lock, "{summary}");
    assert_eq!(summary.checkpoint, "recorded", "{summary}");
    // The aborted job was dropped, not left running.
    assert!(tokio::time::timeout(Duration::from_secs(1), observed)
        .await
        .is_ok());
    drop(held);
    // Shutdown entry ended recovery admission.
    let (ran, never) = tokio::sync::oneshot::channel::<()>();
    runtime
        .spawn_recovery(async move {
            let _ = ran.send(());
        })
        .await;
    assert!(
        never.await.is_err(),
        "a recovery job started after the stop"
    );
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_local_failure_preserves_batch_and_stale_revision_stops_it() {
    let root = std::env::temp_dir().join(format!("worker-local-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    let owner = runtime.host.executor.publication(|store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create("t", "Work", "owner")?;
        store.write(|db| {
            db.execute_batch("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t';
                INSERT INTO runtime_nodes VALUES
                ('t',1,'local','worker-explorer','Local','[]','[]','execution','running','a',NULL),
                ('t',1,'sibling','worker-explorer','Independent','[]','[]','execution','running','b',NULL);")?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    let (batch, sibling) = watch::channel(false);
    let stale = std::sync::atomic::AtomicBool::new(false);
    let order = Arc::new(WorkerLaunchOrder::default());
    let ticket = order.push("a".into(), runtime.host.capacity_changed.clone());
    let result = runtime.run_assignment("t", &owner,
        &json!({"assignment_ref":"a","node":"local","role":"worker-explorer","stage":"execution"}),
        sibling.clone(), ticket).await;
    runtime
        .settle_batch_turn("t", 1, result, &batch, &stale)
        .await
        .unwrap();
    assert!(!*sibling.borrow());
    runtime
        .host
        .executor
        .write(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT status FROM runtime_nodes WHERE assignment_ref='a'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "failed"
            );
            assert_eq!(
                db.query_row(
                    "SELECT status FROM runtime_nodes WHERE assignment_ref='b'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "running"
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='WORKER_FAILED'
            AND json_extract(payload_json,'$.reason')='native_route_authorization_unavailable'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='t'", [])?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime
        .settle_batch_turn("t", 1, Ok(()), &batch, &stale)
        .await
        .unwrap();
    assert!(*sibling.borrow());
    assert!(stale.load(std::sync::atomic::Ordering::SeqCst));
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

// A turn whose state read fails still signals the batch (siblings must not keep running).
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_state_read_after_a_turn_still_signals_the_batch() {
    let root = std::env::temp_dir().join(format!("batch-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let (batch, sibling) = watch::channel(false);
    let stale = std::sync::atomic::AtomicBool::new(false);
    let outcome = runtime
        .settle_batch_turn("no-such-task", 1, Ok(()), &batch, &stale)
        .await;
    assert!(outcome.is_err());
    assert!(
        *sibling.borrow(),
        "siblings must be signalled on every exit path"
    );
    // A failed turn signals the batch too.
    let (batch, sibling) = watch::channel(false);
    let _ = runtime
        .settle_batch_turn(
            "no-such-task",
            1,
            Err(CoreError::Refused("x")),
            &batch,
            &stale,
        )
        .await;
    assert!(*sibling.borrow());
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}
// Installing a pump for a task that already has one cancels it and waits for it to
// finish; the new driver is never visible while the old one may still be running.
#[tokio::test(flavor = "multi_thread")]
async fn installing_a_pump_cancels_and_awaits_the_prior_driver() {
    let root = std::env::temp_dir().join(format!("pump-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let (cancel1, mut cancelled1) = watch::channel(false);
    let (done1, finished1) = watch::channel(false);
    runtime.install_pump("t".into(), cancel1, finished1).await;
    let (cancel2, _cancelled2) = watch::channel(false);
    let (_done2, finished2) = watch::channel(false);
    let r = runtime.clone();
    let second = tokio::spawn(async move { r.install_pump("t".into(), cancel2, finished2).await });
    cancelled1.changed().await.unwrap();
    assert!(*cancelled1.borrow());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !second.is_finished(),
        "replacement must wait for the prior driver"
    );
    done1.send_replace(true);
    second.await.unwrap();
    assert_eq!(runtime.pumps.lock().await.len(), 1);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}
// A driver job that ended without signalling (its sender dropped, e.g. a panic)
// no longer runs: settling the task must not fail every later owner control.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_gone_without_signalling_is_settled() {
    let root = std::env::temp_dir().join(format!("pump-gone-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let (cancel, mut cancelled) = watch::channel(false);
    let (done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    let job = tokio::spawn(async move {
        let _ = cancelled.changed().await;
        drop(done);
    });
    runtime.settle_task("t").await.unwrap();
    job.await.unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}
async fn held_writer_fixture() -> (Arc<Runtime>, OwnerEpoch, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("held-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let owners = runtime.host.executor.publication(|store| {
        let machine = cortex_core::lifecycle::TaskMachine::new(store);
        let waiting = machine.create("waiting", "Reset test", "owner")?;
        machine.create("holder", "formatAll", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('holder',1,'formatAll','worker-backend-dev','o','[]','[\"test/counter.test.js\"]','execution','running','ha',NULL)", [])?;
            db.execute("INSERT INTO delegation_provisioning VALUES ('ha','holder',NULL,'hx','worker-backend-dev','ready','ambiguous',NULL,'hc',NULL,NULL,NULL,NULL,NULL,1,'0','0')", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('waiting',1,'reset','worker-backend-dev','o','[]','[\"test\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        })?;
        Ok(waiting)
    }).unwrap().await.unwrap().unwrap();
    (runtime, owners, root)
}

#[tokio::test]
async fn owner_steering_wakes_write_wait_while_holder_still_runs() {
    let (runtime, owner, root) = held_writer_fixture().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut wait = Box::pin(runtime.wait_for_write_holding(
        "waiting",
        &owner,
        runtime.idle_signals(&cancelled),
        None,
    ));
    poll_pending(wait.as_mut()).await;
    // Queue the input behind the first conflict check on the same writer.
    runtime
        .host
        .executor
        .write(|db| {
            assert!(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='waiting'
             AND type='NATIVE_WRITE_CONFLICT_WAITING')",
                [],
                |row| row.get::<_, bool>(0),
            )?);
            cortex_core::lifecycle::event_tx(
                db,
                "waiting",
                "USER_STEERING",
                json!({"request":"change-scope","delivery":"boundary"}),
            )
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.wake.notify_waiters();
    // The timer cannot win while we keep polling on frozen Tokio time.
    tokio::time::pause();
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    let resumed = loop {
        use futures::FutureExt;
        if let Some(result) = wait.as_mut().now_or_never() {
            break Some(result);
        }
        if std::time::Instant::now() >= limit {
            break None;
        }
        tokio::task::yield_now().await;
    };
    tokio::time::resume();
    drop(wait);
    let conflict = runtime
        .host
        .executor
        .write(|db| cortex_core::scheduler::policy::write_conflict_tx(db, "waiting"))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(conflict.unwrap()["holder_task"], "holder");
    assert!(resumed
        .expect("owner input must return control to the pump")
        .unwrap());
}

// A ready step whose file another unfinished task's worker holds waits for it (one
// recorded wait), instead of stopping the task as `native_continuation_unavailable`;
// it claims again once the holder's task is cancelled.
#[tokio::test]
async fn a_step_held_by_another_tasks_writer_waits_until_the_holding_ends() {
    let (runtime, owners, root) = held_writer_fixture().await;
    let (_cancel, cancelled) = watch::channel(false);
    let mut wait = Box::pin(runtime.wait_for_write_holding(
        "waiting",
        &owners,
        runtime.idle_signals(&cancelled),
        None,
    ));
    poll_pending(wait.as_mut()).await;
    let count = |runtime: Arc<Runtime>| async move {
        runtime.host.executor.read(|db| Ok(db.query_row(
            "SELECT count(*)||':'||coalesce(max(json_extract(payload_json,'$.holder_task')),'') FROM runtime_events WHERE type='NATIVE_WRITE_CONFLICT_WAITING' AND task_id='waiting'",
            [], |r| r.get::<_, String>(0))?)).unwrap().await.unwrap().unwrap()
    };
    // Observe the real SQLite event rather than guessing how long the executor takes.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while count(runtime.clone()).await != "1:holder" {
        assert!(
            std::time::Instant::now() < deadline,
            "holder event not recorded"
        );
    }
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='CANCELLED' WHERE task_id='holder'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    // The first poll wrote the event; poll its completed result now to register
    // the real retry timer, then advance it without sleeping on the wall clock.
    tokio::time::pause();
    poll_pending(wait.as_mut()).await;
    tokio::time::advance(Duration::from_millis(1001)).await;
    tokio::time::resume();
    assert!(tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap());
    assert_eq!(count(runtime.clone()).await, "1:holder");
    let ended = runtime.host.executor.read(|db| Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='waiting' AND type='NATIVE_WRITE_CONFLICT_WAIT_ENDED'",
        [], |r| r.get::<_, i64>(0))?)).unwrap().await.unwrap().unwrap();
    assert_eq!(ended, 1);
    // Nothing held: no wait at all.
    let (_cancel, cancelled) = watch::channel(false);
    let owner = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id='waiting'",
                [],
                |r| {
                    Ok(OwnerEpoch {
                        owner: r.get(0)?,
                        epoch: r.get(1)?,
                    })
                },
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(!runtime
        .wait_for_write_holding("waiting", &owner, runtime.idle_signals(&cancelled), None)
        .await
        .unwrap());
    // Simulate reopening after the holder released while this driver was down.
    runtime
        .host
        .executor
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "waiting",
                "NATIVE_WRITE_CONFLICT_WAITING",
                json!({"node":"reset","holder_task":"holder","paths":["test"]}),
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(!runtime
        .wait_for_write_holding("waiting", &owner, runtime.idle_signals(&cancelled), None)
        .await
        .unwrap());
    let ended = runtime.host.executor.read(|db| Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='waiting' AND type='NATIVE_WRITE_CONFLICT_WAIT_ENDED'",
        [], |r| r.get::<_, i64>(0))?)).unwrap().await.unwrap().unwrap();
    assert_eq!(ended, 2);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
async fn retained_checkout_wait_rechecks_workspace_writer_admission_while_holder_runs() {
    let root =
        std::env::temp_dir().join(format!("checkout-recheck-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open_with(
                &path,
                key(&path)?,
                "project",
                Arc::new(UnqualifiedRoutes),
                false,
                Some(path.join("machine")),
            )
            .map(|(runtime, _)| runtime)
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let owner = runtime
        .host
        .executor
        .publication(|store| {
            let machine = cortex_core::lifecycle::TaskMachine::new(store);
            let waiting = machine.create("waiting", "Independent writer", "owner")?;
            machine.create("holder", "Checkout-wide verification", "owner")?;
            let root = store.key().checkout_root();
            store.write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='waiting'",
                    [],
                )?;
                db.execute(
                    "UPDATE runtime_tasks SET state='VERIFYING',revision=1 WHERE task_id='holder'",
                    [],
                )?;
                db.execute(
                "INSERT INTO runtime_nodes VALUES ('waiting',1,'write','worker-backend-dev','Edit',
                 '[]','[\"target.txt\"]','execution','pending',NULL,NULL)",
                [],
            )?;
                let hold =
                    cortex_core::scheduler::policy::write_conflict_tx(db, "waiting")?.unwrap();
                assert_eq!(hold["paths"], json!([root]));
                assert!(hold["sprint_settlement"].is_null());
                cortex_core::lifecycle::event_tx(
                    db,
                    "waiting",
                    "NATIVE_WRITE_CONFLICT_WAITING",
                    hold,
                )?;
                Ok(())
            })?;
            Ok(waiting)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let (_cancel, cancelled) = watch::channel(false);
    assert!(tokio::time::timeout(
        Duration::from_secs(5),
        runtime.wait_for_write_holding("waiting", &owner, runtime.idle_signals(&cancelled), None),
    )
    .await
    .expect("Workspace should retry admission while the holder is still verifying")
    .unwrap());
    runtime
        .host
        .executor
        .write(|db| {
            let hold = cortex_core::scheduler::policy::write_conflict_tx(db, "waiting")?.unwrap();
            assert_eq!(
                hold["holder_task"], "holder",
                "canonical checkout is still held"
            );
            let events: (u32, u32) = db.query_row(
                "SELECT count(*) FILTER (WHERE type='NATIVE_WRITE_CONFLICT_WAITING'),
                    count(*) FILTER (WHERE type='NATIVE_WRITE_CONFLICT_WAIT_ENDED')
             FROM runtime_events WHERE task_id='waiting'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                events,
                (1, 0),
                "the retained wait stays open until a claim or release"
            );
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn retained_review_wait_rechecks_when_the_canonical_writer_changes() {
    let root = std::env::temp_dir().join(format!("review-wait-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open_with(
                &path,
                key(&path)?,
                "project",
                Arc::new(UnqualifiedRoutes),
                false,
                Some(path.join("machine")),
            )
            .map(|(runtime, _)| runtime)
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let owner = runtime.host.executor.publication(|store| {
        let machine = cortex_core::lifecycle::TaskMachine::new(store);
        let owner = machine.create("waiting", "Independent review", "owner")?;
        machine.create("original", "Unbound writer", "owner")?;
        machine.create("replacement", "Canonical writer", "owner")?;
        store.write(|db| {
            db.execute_batch("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='waiting';
                UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id IN ('original','replacement');
                INSERT INTO runtime_nodes VALUES
                ('waiting',1,'review','worker-code-reviewer','Review','[]','[]','review','pending',NULL,NULL),
                ('original',1,'write','worker-backend-dev','Edit','[]','[\"target.txt\"]','execution','running',NULL,NULL),
                ('replacement',1,'write','worker-backend-dev','Edit','[]','[\"target.txt\"]','execution','pending',NULL,NULL);")?;
            cortex_core::lifecycle::event_tx(
                db, "waiting", "NATIVE_PROJECT_WRITTEN", json!({"path":"target.txt"}),
            )?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    let (_cancel, cancelled) = watch::channel(false);
    let mut wait = Box::pin(runtime.wait_for_write_holding(
        "waiting",
        &owner,
        runtime.idle_signals(&cancelled),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            poll_pending(wait.as_mut()).await;
            let waiting = runtime
                .host
                .executor
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='waiting'
                AND type='NATIVE_WRITE_CONFLICT_WAITING'
                AND json_extract(payload_json,'$.holder_task')='original')",
                        [],
                        |row| row.get::<_, bool>(0),
                    )?)
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            if waiting {
                break;
            }
        }
    })
    .await
    .expect("review wait was not persisted");
    runtime
        .host
        .executor
        .write(|db| {
            assert!(!cortex_core::scheduler::policy::review_snapshot_candidate(
                db, "waiting"
            )?);
            db.execute_batch(
                "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='original';
            UPDATE runtime_nodes SET status='running',assignment_ref='replacement-a'
            WHERE task_id='replacement';",
            )?;
            assert!(cortex_core::scheduler::policy::review_snapshot_candidate(
                db, "waiting"
            )?);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.wake.notify_waiters();
    assert!(tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("review wait did not return to admission with the replacement still holding")
        .unwrap());
    runtime
        .host
        .executor
        .read(|db| {
            let blocker = cortex_core::scheduler::policy::review_writer_tx(db, "waiting")?.unwrap();
            assert_eq!(blocker["holder_task"], "replacement");
            assert_eq!(blocker["holder_assignment"], "replacement-a");
            let events: (u32, u32, u32) = db.query_row(
                "SELECT count(*) FILTER (WHERE type='NATIVE_WRITE_CONFLICT_WAITING'),
                count(*) FILTER (WHERE type='NATIVE_WRITE_CONFLICT_WAIT_ENDED'),
                count(*) FILTER (WHERE type='ASSIGNMENT_CREATED')
             FROM runtime_events WHERE task_id='waiting'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(events, (2, 0, 0));
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn owner_file_lease_wait_is_visible_and_rechecks_release_and_expiry() {
    use cortex_core::store::owner_file_leases as leases;
    let root = std::env::temp_dir().join(format!("lease-wait-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    for (task, expire) in [("release", false), ("expire", true)] {
        let (owner, epoch, checkout, file, token) = runtime.host.executor.publication(move |store| {
            let checkout = leases::Checkout::identify(store.key().root())?;
            let file = leases::RelativePath::new("file.txt")?;
            let epoch = leases::EditorEpoch::new();
            let editor = leases::Editor { epoch: &epoch, session: "fixture-owner" };
            let owner = cortex_core::lifecycle::TaskMachine::new(store).create(task, "Lease wait", "owner")?;
            let token = store.write(|db| {
                leases::activate_editor_tx(db, &epoch)?;
                let token = leases::acquire_tx(db, editor, &checkout, &file)?;
                db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id=?", [task])?;
                db.execute("INSERT INTO runtime_nodes VALUES (?,1,'write','worker-backend-dev','Write','[]','[\"file.txt\"]','execution','pending',NULL,NULL)", [task])?;
                assert!(cortex_core::scheduler::claim_ready_tx(db, task, &owner, "fixture",
                    &cortex_core::scheduler::policy::NativePolicy::default())?.is_empty());
                Ok(token)
            })?;
            Ok((owner, epoch, checkout, file, token))
        }).unwrap().await.unwrap().unwrap();
        let (_cancel, cancelled) = watch::channel(false);
        let mut wait = Box::pin(runtime.wait_for_write_holding(
            task,
            &owner,
            runtime.idle_signals(&cancelled),
            None,
        ));
        poll_pending(wait.as_mut()).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let observed = runtime.host.executor.read(move |db| Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_WRITE_CONFLICT_WAITING'
                     AND json_extract(payload_json,'$.reason')='owner_file_lease_held'
                     AND json_extract(payload_json,'$.paths[0]')='file.txt')", [task], |r| r.get::<_, bool>(0))?
                )).unwrap().await.unwrap().unwrap();
                if observed { break; }
            }
        }).await.expect("owner lease wait was not visible");
        runtime
            .host
            .executor
            .write(move |db| {
                if expire {
                    db.execute("UPDATE code_owner_file_leases SET expires_at=0", [])?;
                } else {
                    let editor = leases::Editor {
                        epoch: &epoch,
                        session: "fixture-owner",
                    };
                    leases::release_tx(db, editor, &checkout, &file, token.expose())?;
                }
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        // The SQL write above completed after the initial conflict write. Register
        // the waiter before sending a release wake or advancing the expiry poll.
        if expire {
            tokio::time::pause();
        }
        poll_pending(wait.as_mut()).await;
        if expire {
            tokio::time::advance(Duration::from_millis(1001)).await;
            tokio::time::resume();
        } else {
            runtime.wake.notify_waiters();
        }
        assert!(tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap()
            .unwrap());
        runtime
            .host
            .executor
            .write(move |db| {
                let claimed = cortex_core::scheduler::claim_ready_tx(
                    db,
                    task,
                    &owner,
                    "fixture",
                    &cortex_core::scheduler::policy::NativePolicy::default(),
                )?;
                assert_eq!(claimed.len(), 1);
                db.execute(
                    "UPDATE runtime_tasks SET state='CANCELLED' WHERE task_id=?",
                    [task],
                )?;
                db.execute(
                    "UPDATE runtime_nodes SET status='completed' WHERE task_id=?",
                    [task],
                )?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}
// A blocking review while the driver advances is a continuation on the strategy
// ladder (no-stop policy): the runtime asks the owner nothing, the driver ends
// without recording the step as one that could not continue, and the continuation
// cites the review report. A later driver error never records a second stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_review_is_a_continuation_and_the_driver_ends() {
    use cortex_core::lifecycle::automatic;
    let root = std::env::temp_dir().join(format!("blocked-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    // The review is bound to an observed project revision.
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let owner = runtime.host.executor.publication(|store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create("t", "Serve HTTPS", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=4,review_cycle=1", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',4,'trace','worker-security-auditor','Trace the proxy path','[]','[\"traefik/**\"]','execution','completed','a1','{}')", [])?;
            let review = json!({"verdict":"BLOCK","summary":"The request chain was not verified.","report_ref":"r_2413b9f526b9","checks":[],
                "findings":[{"node":"trace","files":["traefik/tls.yml"],"cross_cutting":false,"fix":"Forward the visitor address"}]});
            db.execute("INSERT INTO runtime_nodes VALUES ('t',4,'_review_1','worker-code-reviewer','Review','[\"trace\"]','[\"**\"]','review','completed','rv',?)",
                [review.to_string()])?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    let (_cancel, cancelled) = watch::channel(false);
    tokio::time::timeout(
        Duration::from_secs(20),
        runtime.progress("t", &owner, cancelled),
    )
    .await
    .expect("the driver kept running after the continuation")
    .unwrap();
    let facts = runtime
        .host
        .executor
        .read(|db| {
            let stopped: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_DRIVER_STOPPED'",
                [],
                |r| r.get(0),
            )?;
            let questions: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            let (state, blocker): (String, String) = db.query_row(
                "SELECT state,blocker FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let owed = cortex_core::lifecycle::automatic::owed(db, "t")?.map(|o| o.evidence);
            Ok((stopped, questions, state, blocker, owed))
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        facts.0, 0,
        "the driver recorded a stop after the continuation"
    );
    assert_eq!(facts.1, 0, "the owner was asked");
    assert_eq!(
        (facts.2.as_str(), facts.3.as_str()),
        ("RECOVERING", "automatic_continuation_pending")
    );
    let evidence = facts.4.expect("a continuation is owed");
    assert_eq!(evidence["reason"], "review_blocked");
    assert_eq!(evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
    assert_eq!(evidence["strategy_owner"], "coordinator");
    let packet = &evidence["review_recovery"];
    assert_eq!(packet["review"], "_review_1");
    assert_eq!(packet["report_ref"], "r_2413b9f526b9");
    assert_eq!(packet["verdict"], "BLOCK");
    assert_eq!(packet["findings"][0]["fix"], "Forward the visitor address");
    assert!(!evidence["available_recovery_strategies"]
        .as_array()
        .unwrap()
        .contains(&json!(automatic::TARGETED_REPAIR)));
    assert!(evidence["reports"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["reportId"] == "r_2413b9f526b9"));
    // A driver error arriving now records no second continuation.
    runtime
        .stop_after_error(
            "t",
            &owner,
            CoreError::Refused("native_continuation_unavailable"),
            watch::channel(false).1,
        )
        .await;
    let count = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='AUTOMATIC_CONTINUATION'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count, 1);
    // The late driver error must leave the original decision available.
    // Only the coordinator can now choose how to address the blocked review.
    runtime.host.executor.write(move |db| {
        let pending = automatic::owed(db, "t")?.expect("decision still owed");
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_none());
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type IN ('ASSIGNMENT_CREATED','CONSULTATION_REQUIRED','AUTOMATIC_TECHNICAL_CONSULTATION_STARTED',
                         'TARGETED_REVIEW_REPAIR_ASSIGNED','COORDINATOR_RECOVERY_STRATEGY_SELECTED')",
            [], |r| r.get::<_, i64>(0))?, 0, "work dispatched before the coordinator chose a strategy");
        assert_eq!(db.query_row("SELECT count(*) FROM delegation_provisioning WHERE task_id='t'",
            [], |r| r.get::<_, i64>(0))?, 0, "a session was provisioned before the decision turn");
        super::refill_tests::choose_review_strategy(db, &owner, "repair",
            "Trace the visitor address across the proxy chain and verify each hop before review.")?;
        let chosen = automatic::owed(db, "t")?.expect("coordinator decision");
        assert_eq!(chosen.evidence["strategy"], "repair");
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND node_id GLOB '_fix_*'",
            [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

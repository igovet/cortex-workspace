//! The per-task scheduling watchdog: a task that runs nothing, waits on nothing and
//! recorded nothing for three minutes has its scheduling decision re-run, observably.
use super::*;
use cortex_core::lifecycle::scheduling_watchdog as watchdog;

const NODES: &str = "INSERT INTO runtime_nodes VALUES
    ('t',1,'a','worker-explorer','A','[]','[]','execution','completed','asg-a','{}'),
    ('t',1,'b','worker-explorer','B','[\"a\"]','[]','execution','pending',NULL,NULL);";

async fn open(root: &std::path::Path) -> Arc<Runtime> {
    let path = root.to_owned();
    Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
        })
        .await
        .unwrap()
        .unwrap(),
    )
}

async fn write(runtime: &Runtime, sql: &'static str) {
    runtime
        .host
        .executor
        .write(move |db| {
            db.execute_batch(sql)?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
}

/// A task in `state` whose recorded events are `age` seconds old.
async fn task(runtime: &Runtime, state: &'static str, age: i64) {
    runtime
        .host
        .executor
        .publication(move |store| {
            cortex_core::lifecycle::TaskMachine::new(store).create("t", "Goal", "owner")?;
            store.write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state=?, revision=1 WHERE task_id='t'",
                    [state],
                )?;
                db.execute_batch(NODES)?;
                Ok(())
            })
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    age_events(runtime, age).await;
}

async fn age_events(runtime: &Runtime, age: i64) {
    runtime
        .host
        .executor
        .write(move |db| {
            db.execute(
                "UPDATE runtime_events SET created_at=strftime('%Y-%m-%dT%H:%M:%f+00:00',?,'unixepoch')",
                [unix_seconds() - age],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
}

async fn owner(runtime: &Runtime) -> OwnerEpoch {
    runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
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
        .unwrap()
}

/// The actions of the recorded watchdog firings, oldest first.
async fn firings(runtime: &Runtime) -> Vec<String> {
    runtime
        .host
        .executor
        .read(|db| {
            Ok(db
                .prepare(
                    "SELECT json_extract(payload_json,'$.action') FROM runtime_events
                     WHERE task_id='t' AND type='TASK_SCHEDULING_WATCHDOG' ORDER BY id",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

async fn count(runtime: &Runtime, kind: &'static str) -> i64 {
    runtime
        .host
        .executor
        .read(move |db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                [kind],
                |r| r.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("watchdog-{name}-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    root
}

#[test]
fn repeats_without_progress_back_off_to_half_an_hour() {
    assert_eq!(watchdog::gap_after(1), 360);
    assert_eq!(watchdog::gap_after(2), 720);
    assert_eq!(watchdog::gap_after(4), watchdog::MAX_GAP_SECS);
    assert_eq!(watchdog::gap_after(40), watchdog::MAX_GAP_SECS);
}

/// Owner stores 2026-12-10/11: after WORKER_COMPLETED and integration no dispatch
/// happened for 2.5 h until a restart, while the driver was installed. The watchdog
/// wakes the driver first, then cancels a driver the wake did not move and resumes the
/// task through the ordinary resume path; both firings are recorded.
#[tokio::test]
async fn a_driver_that_missed_its_wake_is_woken_then_restarted() {
    let root = scratch("driven");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 300).await;
    let (cancel, mut cancelled) = watch::channel(false);
    let (done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    // A stuck driver that ends only when cancelled.
    let driver = tokio::spawn(async move {
        let _ = cancelled.wait_for(|c| *c).await;
        done.send_replace(true);
    });
    let owner = owner(&runtime).await;
    assert_eq!(
        runtime.scheduling_watchdog("t", &owner).await.unwrap(),
        Some(watchdog::gap_after(1))
    );
    assert_eq!(firings(&runtime).await, ["wake"]);
    // Not again before its gap.
    assert!(matches!(
        runtime.scheduling_watchdog("t", &owner).await.unwrap(),
        Some(wait) if wait > 0
    ));
    assert_eq!(firings(&runtime).await, ["wake"]);
    // The wake moved nothing: past the gap the driver is cancelled and the task resumed.
    age_events(&runtime, 1_000).await;
    runtime.scheduling_watchdog("t", &owner).await.unwrap();
    assert_eq!(firings(&runtime).await, ["wake", "restart_driver"]);
    tokio::time::timeout(Duration::from_secs(10), driver)
        .await
        .expect("the stuck driver was cancelled")
        .unwrap();
    assert_eq!(count(&runtime, "NATIVE_TASK_CONTINUED").await, 1);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// A dependency coordinator started and never produced a turn for 4 h: a PLANNING task
/// with no driver and nothing recorded is resumed, and a repeat waits out its gap.
#[tokio::test]
async fn a_driverless_planning_task_is_resumed_once_per_gap() {
    let root = scratch("planning");
    let runtime = open(&root).await;
    task(&runtime, "PLANNING", 300).await;
    let owner = owner(&runtime).await;
    // Too recent: the next look is owed when three minutes have passed.
    age_events(&runtime, 60).await;
    assert_eq!(
        runtime.scheduling_watchdog("t", &owner).await.unwrap(),
        Some(watchdog::IDLE_SECS - 60)
    );
    assert!(firings(&runtime).await.is_empty());
    age_events(&runtime, 300).await;
    let _ = runtime.scheduling_watchdog("t", &owner).await;
    let _ = runtime.scheduling_watchdog("t", &owner).await;
    assert_eq!(firings(&runtime).await, ["resume"]);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// A live turn (its engine start and command admission included), a running command or
/// a registered wait keep the watchdog quiet.
#[tokio::test]
async fn a_live_turn_or_a_registered_wait_keeps_the_watchdog_quiet() {
    let root = scratch("quiet");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 300).await;
    let (cancel, _cancelled) = watch::channel(false);
    let (_done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    let owner = owner(&runtime).await;
    {
        let _turn = runtime.live_turn("t");
        runtime.scheduling_watchdog("t", &owner).await.unwrap();
        assert!(firings(&runtime).await.is_empty());
    }
    write(
        &runtime,
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
         VALUES('q','t','k','Q?','[]','open','2026-01-01T00:00:00+00:00')",
    )
    .await;
    assert_eq!(
        runtime.scheduling_watchdog("t", &owner).await.unwrap(),
        None
    );
    assert!(firings(&runtime).await.is_empty());
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

async fn bind_watchdog_card(runtime: &Runtime, root: &std::path::Path) {
    let root = root.to_str().unwrap().to_owned();
    runtime
        .host
        .executor
        .write(move |db| {
            let at = cortex_core::now();
            db.execute(
                "INSERT OR IGNORE INTO workspace_projects VALUES ('project',?,'owner',?,1)",
                (&root, &at),
            )?;
            db.execute(
                "INSERT INTO acp_host_sessions VALUES ('watchdog-session',?,'t','{}','{}','[]',?,NULL)",
                (&root, &at),
            )?;
            db.execute(
                "INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                 VALUES ('watchdog-card','project','Watchdog task','watchdog-run',?)",
                [&at],
            )?;
            db.execute(
                "INSERT INTO workspace_executions VALUES ('watchdog-run','watchdog-card','t','watchdog-session',1,1,?)",
                [&at],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
}

async fn watchdog_card(
    runtime: &Runtime,
    root: &std::path::Path,
) -> workspace_protocol::read::TaskProjection {
    let root = root.to_str().unwrap().to_owned();
    runtime
        .host
        .executor
        .read(move |db| {
            cortex_core::projections::task_detail(db, "project", &root, "watchdog-card")
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn stale_scheduling_wait_rechecks_the_write_holder_and_wakes_the_driver() {
    let root = scratch("stale-write-holding");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 0).await;
    bind_watchdog_card(&runtime, &root).await;
    runtime
        .host
        .executor
        .publication(|store| {
            cortex_core::lifecycle::TaskMachine::new(store).create("holder", "Checkout verification", "owner")?;
            store.write(|db| {
                db.execute_batch(
                    "UPDATE runtime_tasks SET state='VERIFYING',revision=1 WHERE task_id='holder';
                     UPDATE runtime_nodes SET role='worker-backend-dev',scope_json='[\"target.txt\"]'
                      WHERE task_id='t' AND node_id='b';",
                )?;
                let blocker = cortex_core::lifecycle::admission::write_blocker_tx(db, "t")?.unwrap();
                assert_eq!(blocker["holder_task"], "holder");
                cortex_core::lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING", blocker)?;
                Ok(())
            })
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let (cancel, cancelled) = watch::channel(false);
    let (_done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    let owner = owner(&runtime).await;
    runtime.scheduling_watchdog("t", &owner).await.unwrap();
    assert_eq!(count(&runtime, watchdog::STALE_WAIT_EVENT).await, 0);
    age_events(&runtime, watchdog::IDLE_SECS + 10).await;
    for _ in 0..2 {
        assert!(runtime
            .scheduling_watchdog("t", &owner)
            .await
            .unwrap()
            .is_some());
    }
    assert_eq!(count(&runtime, watchdog::STALE_WAIT_EVENT).await, 1);
    assert!(firings(&runtime).await.is_empty());
    runtime
        .host
        .executor
        .read(|db| {
            let payload: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=?",
                [watchdog::STALE_WAIT_EVENT],
                |row| row.get(0),
            )?;
            let wait: Value = serde_json::from_str(&payload)?;
            assert_eq!(wait["kind"], "write_lease");
            assert_eq!(wait["blocker"]["holder_task"], "holder");
            assert_eq!(wait["blocker"]["node"], "b");
            let context = cortex_core::recovery_context::snapshot(db, "t")?;
            let current = &context["scheduling_wait"];
            assert_eq!(current["source_event"], wait["source_event"]);
            assert_eq!(current["blocker"]["holder_task"], "holder");
            assert!(current["next_step"]
                .as_str()
                .unwrap()
                .contains("rechecks write availability"));
            let wait_seconds = wait["wait_seconds"].as_i64().unwrap();
            assert!(wait_seconds >= watchdog::IDLE_SECS);
            eprintln!("watchdog write-holding test observed wait_seconds={wait_seconds}");
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();

    let card = watchdog_card(&runtime, &root).await;
    let reason = card.wait_reason.as_deref().unwrap();
    assert!(
        reason.contains("Checkout verification") && reason.contains(" · 3 min"),
        "{reason}"
    );
    assert_eq!(card.checkout_wait_work_continues(), Some(false));
    assert!(card
        .warnings
        .iter()
        .any(|warning| warning == "stale_wait_no_active_work"));
    eprintln!("watchdog projected write blocker: {reason}");

    // Release while the driver is asleep. The watchdog checks live admission
    // and wakes the driver even before the ordinary idle grace has elapsed.
    let release_clock = std::time::Instant::now();
    write(
        &runtime,
        "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='holder'",
    )
    .await;
    age_events(&runtime, 0).await;
    {
        let wake = runtime.wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        runtime.scheduling_watchdog("t", &owner).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), wake)
            .await
            .unwrap();
        eprintln!(
            "watchdog release to observed wake: {} ms",
            release_clock.elapsed().as_millis()
        );
    }
    assert_eq!(firings(&runtime).await, ["wake"]);
    assert!(!runtime
        .wait_for_write_holding("t", &owner, runtime.idle_signals(&cancelled), None)
        .await
        .unwrap());
    assert_eq!(count(&runtime, "NATIVE_WRITE_CONFLICT_WAIT_ENDED").await, 1);
    let card = watchdog_card(&runtime, &root).await;
    runtime
        .host
        .executor
        .read(|db| {
            assert!(cortex_core::recovery_context::snapshot(db, "t")?
                .get("scheduling_wait")
                .is_none());
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert!(!card
        .warnings
        .iter()
        .any(|warning| warning == "stale_scheduling_wait"));
    assert!(card.wait_reason.is_none(), "{:?}", card.wait_reason);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn stale_scheduling_wait_names_a_dependency_without_a_producer() {
    let root = scratch("stale-dependency");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 0).await;
    bind_watchdog_card(&runtime, &root).await;
    write(
        &runtime,
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
         VALUES('t','NATIVE_TASK_SETTINGS','runtime',
              json_object('settings',json_object('language','ru')),'2026-01-01T00:00:00+00:00'),
              ('t','WORKER_WAIT_CHANGED','runtime',
              json_object('wait_id','dep','kind','dependency','status','parked',
                          'node_id','b','revision',1),'2026-01-01T00:00:00+00:00')",
    )
    .await;
    age_events(&runtime, watchdog::IDLE_SECS + 10).await;
    let (cancel, _cancelled) = watch::channel(false);
    let (_done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    let owner = owner(&runtime).await;
    runtime.scheduling_watchdog("t", &owner).await.unwrap();
    assert_eq!(count(&runtime, watchdog::STALE_WAIT_EVENT).await, 1);
    assert_eq!(firings(&runtime).await, ["wake"]);
    runtime
        .host
        .executor
        .read(|db| {
            let payload: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=?",
                [watchdog::STALE_WAIT_EVENT],
                |row| row.get(0),
            )?;
            let wait: Value = serde_json::from_str(&payload)?;
            assert_eq!(wait["kind"], "dependency");
            assert_eq!(wait["blocker"]["node"], "b");
            assert!(wait["blocker"]["producer"].is_null());
            let context = cortex_core::recovery_context::snapshot(db, "t")?;
            let current = &context["scheduling_wait"];
            assert_eq!(current["source_event"], wait["source_event"]);
            assert_eq!(current["blocker"]["node"], "b");
            assert!(current["wait_seconds"].as_i64().unwrap() >= watchdog::IDLE_SECS);
            assert!(current["next_step"]
                .as_str()
                .unwrap()
                .contains("accepted result"));
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let card = watchdog_card(&runtime, &root).await;
    let reason = card.wait_reason.as_deref().unwrap();
    assert_eq!(
        reason,
        "Step “b” is waiting for a dependency with no assigned producer · 3 min"
    );
    assert!(card
        .warnings
        .iter()
        .any(|warning| warning == "stale_wait_no_active_work"));
    eprintln!("watchdog projected dependency blocker: {reason}");
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn stale_scheduling_wait_distinguishes_a_failed_producer_and_a_live_sibling() {
    let root = scratch("stale-dependency-sibling");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 0).await;
    bind_watchdog_card(&runtime, &root).await;
    write(
        &runtime,
        "UPDATE runtime_nodes SET status='failed' WHERE task_id='t' AND node_id='a';
         INSERT INTO runtime_nodes VALUES
            ('t',1,'c','worker-explorer','C','[]','[]','execution','running','asg-c',NULL);
         INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
            VALUES ('asg-c','t','attempt-c','worker-explorer','ready','ready','channel-c','session-c',1,'now','now');
         INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
            VALUES ('channel-c','fixture','t','thread','worker','asg-c','attempt-c',1,'now');
         INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
            ('t','WORKER_WAIT_CHANGED','runtime',json_object('wait_id','dep','kind','dependency','status','parked',
                'node_id','b','producer','a','revision',1),'2026-01-01T00:00:00+00:00'),
            ('t','WORKER_WAIT_CHANGED','runtime',json_object('wait_id','command','kind','command','status','resuming',
                'assignment_ref','asg-c','channel_id','channel-c','node_id','c','revision',1),'2026-01-01T00:00:00+00:00'),
            ('t','NATIVE_ATTEMPT_DELIVERY','runtime',json_object('attempt','attempt-c','assignment_ref','asg-c'),'2026-01-01T00:00:00+00:00');",
    )
    .await;
    age_events(&runtime, watchdog::IDLE_SECS + 10).await;
    let card = watchdog_card(&runtime, &root).await;
    assert_eq!(
        card.wait_reason.as_deref(),
        Some("Step “b” is waiting for step “a”, which failed · 3 min")
    );
    assert!(card
        .warnings
        .iter()
        .any(|w| w == "stale_wait_work_continues"));
    write(
        &runtime,
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
            ('t','NATIVE_TURN_SETTLED','runtime',json_object('channel_id','channel-c'),'2026-01-01T00:00:00+00:00')",
    )
    .await;
    let card = watchdog_card(&runtime, &root).await;
    assert!(card
        .warnings
        .iter()
        .any(|w| w == "stale_wait_no_active_work"));
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn stale_scheduling_wait_releases_only_after_an_accepted_dependency_result() {
    let root = scratch("stale-dependency-result");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 0).await;
    bind_watchdog_card(&runtime, &root).await;
    write(
        &runtime,
        "UPDATE runtime_nodes SET status='pending',result_json=NULL WHERE task_id='t' AND node_id='a';
         INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
         VALUES('t','WORKER_WAIT_CHANGED','runtime',
              json_object('wait_id','dep','kind','dependency','status','parked',
                 'node_id','b','producer','a','revision',1),'2026-01-01T00:00:00+00:00')",
    )
    .await;
    age_events(&runtime, watchdog::IDLE_SECS + 10).await;
    runtime
        .host
        .executor
        .write(|db| {
            watchdog::record_wait_tx(db, "t", unix_seconds())?;
            // Completion without a bound report does not unblock a parked consumer.
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='t' AND node_id='a'",
                [],
            )?;
            cortex_core::lifecycle::event_tx(db, "t", "NATIVE_TEST_OBSERVATION", json!({}))?;
            assert!(matches!(
                watchdog::check(db, "t", unix_seconds())?,
                watchdog::Check::NotBefore(_)
            ));
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let blocked = watchdog_card(&runtime, &root).await;
    assert!(
        blocked.wait_reason.as_deref().is_some_and(|reason| {
            reason.contains("Step “b” is waiting for step “a”") && reason.contains(" · 3 min")
        }),
        "{:?}",
        blocked.wait_reason
    );
    assert!(blocked
        .warnings
        .iter()
        .any(|warning| warning == "stale_scheduling_wait"));

    let release_clock = std::time::Instant::now();
    runtime
        .host
        .executor
        .write(|db| {
            // Seed the same durable binding the dependency decision requires.
            db.execute(
                "INSERT INTO reports(id,task_id,kind,filename,created_at)
             VALUES('report-a','t','worker','report-a.md',?)",
                [cortex_core::now()],
            )?;
            db.execute(
                "UPDATE runtime_nodes SET result_json=json_object('report_ref','report-a')
             WHERE task_id='t' AND node_id='a'",
                [],
            )?;
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "WORKER_COMPLETED",
                json!({"assignment_ref":"asg-a","result":{"report_ref":"report-a"}}),
            )?;
            assert!(matches!(
                watchdog::check(db, "t", unix_seconds())?,
                watchdog::Check::Due { attempt: 1, .. }
            ));
            assert!(cortex_core::recovery_context::snapshot(db, "t")?
                .get("scheduling_wait")
                .is_none());
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let released = watchdog_card(&runtime, &root).await;
    assert!(released.wait_reason.is_none(), "{:?}", released.wait_reason);
    assert!(!released.warnings.iter().any(|warning| {
        matches!(
            warning.as_str(),
            "stale_scheduling_wait" | "stale_wait_no_active_work"
        )
    }));
    eprintln!(
        "Dependency report binding to cleared card {:?}",
        release_clock.elapsed()
    );
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

async fn interruptions(runtime: &Runtime) -> Vec<String> {
    runtime
        .host
        .executor
        .read(|db| {
            Ok(db
                .prepare(
                    "SELECT json_extract(payload_json,'$.action') FROM runtime_events
                     WHERE task_id='t' AND type='TASK_INTERRUPTION_CONTINUED' ORDER BY id",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

async fn interrupted(runtime: &Runtime) {
    write(
        runtime,
        "UPDATE runtime_tasks SET state='RECOVERING', blocker='turn_interrupted' WHERE task_id='t'",
    )
    .await;
    age_events(runtime, 300).await;
}

/// Owner 2026-12-11: an interrupted turn (engine exit, service restart, stalled driver)
/// left the task RECOVERING with "This turn was interrupted and waits for you … use
/// Continue". The runtime now continues it itself through the Continue transition, and
/// repeated interruptions preserve the same recovery choice.
#[tokio::test]
async fn an_interrupted_turn_reuses_continue_across_repeated_interruptions() {
    let root = scratch("interrupted");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 300).await;
    let owner = owner(&runtime).await;
    // Within the grace nothing happens yet.
    write(
        &runtime,
        "UPDATE runtime_tasks SET state='RECOVERING', blocker='turn_interrupted' WHERE task_id='t'",
    )
    .await;
    age_events(&runtime, 5).await;
    assert!(matches!(
        runtime.continue_interrupted("t", &owner).await.unwrap(),
        Some(wait) if wait > 0 && wait <= watchdog::INTERRUPTION_GRACE_SECS
    ));
    assert!(interruptions(&runtime).await.is_empty());
    for round in 1..=4 {
        interrupted(&runtime).await;
        // The relaunch itself may fail on this fixture's unqualified routes; the
        // continuation is recorded before it.
        let _ = runtime.continue_interrupted("t", &owner).await;
        assert_eq!(interruptions(&runtime).await.len() as i64, round);
        runtime.settle_task("t").await.unwrap();
    }
    assert_eq!(interruptions(&runtime).await, ["continue"; 4]);
    assert_eq!(count(&runtime, "AUTOMATIC_CONTINUATION").await, 0);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// A real owner question, an owner pause or a process not yet confirmed gone keeps the
/// interrupted task waiting.
#[tokio::test]
async fn an_owner_question_or_pause_keeps_an_interrupted_task_waiting() {
    let root = scratch("interrupted-waits");
    let runtime = open(&root).await;
    task(&runtime, "EXECUTING", 300).await;
    let owner = owner(&runtime).await;
    write(
        &runtime,
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
         VALUES('q','t','k','Q?','[]','open','2026-01-01T00:00:00+00:00')",
    )
    .await;
    interrupted(&runtime).await;
    assert_eq!(
        runtime.continue_interrupted("t", &owner).await.unwrap(),
        None
    );
    write(&runtime, "UPDATE pending_questions SET status='answered'").await;
    write(
        &runtime,
        "UPDATE runtime_tasks SET state='RECOVERING', blocker='automatic_continuation_paused' WHERE task_id='t'",
    )
    .await;
    assert_eq!(
        runtime.continue_interrupted("t", &owner).await.unwrap(),
        None
    );
    write(
        &runtime,
        "UPDATE runtime_tasks SET state='PAUSED', blocker=NULL WHERE task_id='t'",
    )
    .await;
    assert_eq!(
        runtime.continue_interrupted("t", &owner).await.unwrap(),
        None
    );
    interrupted(&runtime).await;
    write(&runtime, "INSERT INTO runtime_requests VALUES ('t','pending-command','actor','command_run','digest','{}')").await;
    assert_eq!(
        runtime.continue_interrupted("t", &owner).await.unwrap(),
        None
    );
    assert_eq!(
        runtime
            .host
            .executor
            .read(|db| {
                Ok(db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE request_key='pending-command'",
                    [],
                    |row| row.get::<_, String>(0),
                )?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap(),
        "{}"
    );
    assert!(interruptions(&runtime).await.is_empty());
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

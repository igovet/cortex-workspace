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
    runtime.scheduling_watchdog("t", &owner).await.unwrap();
    assert_eq!(firings(&runtime).await, ["resume"]);
    assert_eq!(count(&runtime, "NATIVE_TASK_CONTINUED").await, 1);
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
    write(&runtime, "UPDATE pending_questions SET status='answered'").await;
    // A write-lease wait recorded by the driver.
    write(
        &runtime,
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
         VALUES('t','NATIVE_WRITE_CONFLICT_WAITING','runtime','{}','2026-01-01T00:00:00+00:00')",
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
/// a repeated interruption takes the next rung of the strategy ladder; nobody is asked.
#[tokio::test]
async fn an_interrupted_turn_is_continued_by_the_runtime_and_repeats_escalate() {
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
    for round in 1..=watchdog::INTERRUPTION_REPEATS {
        interrupted(&runtime).await;
        // The relaunch itself may fail on this fixture's unqualified routes; the
        // continuation is recorded before it.
        let _ = runtime.continue_interrupted("t", &owner).await;
        assert_eq!(interruptions(&runtime).await.len() as i64, round);
        runtime.settle_task("t").await.unwrap();
    }
    assert!(count(&runtime, "TURN_INTERRUPTED").await >= watchdog::INTERRUPTION_REPEATS);
    // A fourth interruption within the window takes the strategy ladder instead.
    interrupted(&runtime).await;
    let _ = runtime.continue_interrupted("t", &owner).await;
    let actions = interruptions(&runtime).await;
    assert_eq!(actions.last().map(String::as_str), Some("escalate"));
    assert_eq!(actions.iter().filter(|a| *a == "continue").count(), 3);
    assert!(count(&runtime, "AUTOMATIC_CONTINUATION").await >= 1);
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
    assert!(interruptions(&runtime).await.is_empty());
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

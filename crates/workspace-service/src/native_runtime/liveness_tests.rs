use super::*;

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

/// How long the fixture task has been idle: past the liveness grace and well under the stall threshold, so a slow
/// restart between setup and the sweep never turns the liveness recovery under test into a stall question.
const IDLE: i64 = 300;
const _: () = assert!(
    IDLE > cortex_core::lifecycle::liveness::GRACE_SECS
        && IDLE + 120 < cortex_core::lifecycle::stall::STALL_SECS
);

/// An EXECUTING task whose recorded events are `age` seconds old.
async fn executing(runtime: &Runtime, age: i64) {
    runtime
        .host
        .executor
        .publication(move |store| {
            cortex_core::lifecycle::TaskMachine::new(store).create("t", "Goal", "owner")?;
            store.write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='t'",
                    [],
                )?;
                db.execute_batch(NODES)?;
                db.execute(
                    "UPDATE runtime_events SET created_at=strftime('%Y-%m-%dT%H:%M:%f+00:00',?,'unixepoch')",
                    [unix_seconds() - age],
                )?;
                Ok(())
            })
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
}

async fn recoveries(runtime: &Runtime) -> i64 {
    runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='TASK_LIVENESS_RECOVERY'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

async fn state(runtime: &Runtime) -> String {
    runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn an_executing_task_without_a_driver_is_handed_to_its_coordinator_and_repeats_back_off() {
    let root = std::env::temp_dir().join(format!("liveness-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let runtime = open(&root).await;
    executing(&runtime, IDLE).await;
    assert_eq!(runtime.liveness_sweep().await.unwrap(), 1);
    assert_eq!(recoveries(&runtime).await, 1);
    // The ordinary technical stop: the task is owed a coordinator continuation.
    assert_eq!(state(&runtime).await, "RECOVERING");
    let owed = runtime
        .host
        .executor
        .read(|db| Ok(cortex_core::lifecycle::automatic::owed(db, "t")?.map(|o| o.evidence)))
        .unwrap()
        .await
        .unwrap()
        .unwrap()
        .expect("a continuation is owed");
    assert_eq!(owed["reason"], "liveness_ready_node_unassigned");
    // The task is no longer in an active state this check covers: nothing repeats.
    assert_eq!(runtime.liveness_sweep().await.unwrap(), 0);
    assert_eq!(recoveries(&runtime).await, 1);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_recovery_that_returns_the_task_to_executing_waits_out_its_backoff() {
    let root =
        std::env::temp_dir().join(format!("liveness-backoff-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let runtime = open(&root).await;
    executing(&runtime, IDLE).await;
    assert_eq!(runtime.liveness_sweep().await.unwrap(), 1);
    for _ in 0..3 {
        // The continuation failed and left the task as it was.
        runtime
            .host
            .executor
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING',blocker=NULL WHERE task_id='t'",
                    [],
                )?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runtime.liveness_sweep().await.unwrap(), 0, "no tight loop");
    }
    assert_eq!(recoveries(&runtime).await, 1);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_task_waiting_on_the_owner_or_driven_is_left_alone() {
    let root = std::env::temp_dir().join(format!("liveness-waits-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let runtime = open(&root).await;
    executing(&runtime, IDLE).await;
    // A live driver.
    let (cancel, _cancelled) = watch::channel(false);
    let (done, finished) = watch::channel(false);
    runtime.install_pump("t".into(), cancel, finished).await;
    assert_eq!(runtime.liveness_sweep().await.unwrap(), 0);
    done.send_replace(true);
    // An open owner question (or permission) is a recorded wait.
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                 VALUES('q','t','k','Q?','[]','open','2026-01-01T00:00:00+00:00')",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runtime.liveness_sweep().await.unwrap(), 0);
    assert_eq!(recoveries(&runtime).await, 0);
    assert_eq!(state(&runtime).await, "EXECUTING");
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_restart_finds_the_violation_again() {
    let root =
        std::env::temp_dir().join(format!("liveness-restart-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let first = open(&root).await;
    executing(&first, IDLE).await;
    first.shutdown().await;
    drop(first);
    let second = open(&root).await;
    assert_eq!(second.liveness_sweep().await.unwrap(), 1);
    assert_eq!(recoveries(&second).await, 1);
    second.shutdown().await;
    drop(second);
    std::fs::remove_dir_all(root).unwrap();
}

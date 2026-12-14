struct HeldPlanRoutes(std::sync::atomic::AtomicUsize);
impl NativeRoutes for HeldPlanRoutes {
    fn route(&self, _: &Path, _: &str) -> CoreResult<SessionRoute> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(CoreError::Refused("fixture_planning_resumed"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_plan_driver_waits_without_model_turns_and_wakes_after_settlement() {
    let root = std::env::temp_dir().join(format!("planning-wait-{}", crate::identity().unwrap()));
    let project = root.join("project");
    let trees = root.join("copies");
    let moved = root.join("unmounted");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir(&trees).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&project)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(project.join("alpha.txt"), "base\n").unwrap();
    git(&["add", "alpha.txt"]);
    git(&["commit", "-qm", "Base"]);
    let routes = Arc::new(HeldPlanRoutes(0.into()));
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let provider = routes.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open_with(
                &project,
                key(&project).unwrap(),
                "project",
                provider,
                false,
                Some(state),
            )
            .unwrap()
            .0
        })
        .await
        .unwrap(),
    );
    let (copies, absent) = (trees.clone(), moved.clone());
    let owner = runtime.host.executor.publication(move |store| {
        use cortex_core::{lifecycle::{event_tx, plan, TaskMachine}, workspace::worktrees::assignments};
        let owner = TaskMachine::new(store).create("t", "Implement the remaining change", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work',
                '[]','[\"alpha.txt\"]','execution','running','a',NULL)", [])?;
            event_tx(db, "t", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                "assignment_ref":"a","revision":1,"ordinary_isolation":true
            }))?;
            Ok(())
        })?;
        let copy = assignments::provision(store, "t", &owner, "a", &copies)?;
        std::fs::write(copy.path().join("alpha.txt"), "unaccepted change\n")?;
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='cancelled' WHERE task_id='t'", [])?;
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                VALUES ('a','t','attempt-a','worker-backend-dev','ready','terminated',1,'now','now')", [])?;
            db.execute("INSERT INTO capacity_reservations VALUES
                ('attempt-a','t','t','a','attempt-a','worker','released','now','now','process_exited')", [])?;
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            Ok(())
        })?;
        std::fs::rename(&copies, &absent)?;
        store.write(|db| {
            let held = plan::accept_tx(db, "t", "owner", "held-plan", &json!({
                "deliverable":"changes",
                "outcomes":[{"id":"remaining","statement":"Finish the implementation"}],
                "tasks":[{"id":"remaining","role":"general","model":"auto",
                    "competencies":["backend","testing"],"delivers":["remaining"],
                    "objective":"Finish the implementation","dependencies":[],"scope":["alpha.txt"]}],
                "verification":[["cargo","test"]]
            }))?;
            assert_eq!(held["recorded"], false);
            assert_eq!(held["question_id"], Value::Null);
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let (driver, authority) = (runtime.clone(), owner.clone());
    let mut progress =
        tokio::spawn(async move { driver.progress("t", &authority, cancelled).await });
    let waiting = tokio::time::timeout(Duration::from_millis(1200), &mut progress).await;
    assert!(
        waiting.is_err(),
        "the held plan must wait before selecting or launching a coordinator: {waiting:?}"
    );
    assert_eq!(routes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    runtime.host.executor.read(|db| {
        assert_eq!(db.query_row("SELECT count(*) FROM pending_questions WHERE task_id='t'", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type IN ('NATIVE_COORDINATOR_CONTINUED','NATIVE_SESSION_CONFIGURED','CONSULTATION_NO_PLAN')",
            [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    std::fs::rename(&moved, &trees).unwrap();
    runtime.wake.notify_waiters();
    let result = tokio::time::timeout(Duration::from_secs(5), progress)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap_err().code(), "fixture_planning_resumed");
    assert_eq!(routes.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    runtime
        .host
        .executor
        .read(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type='PLAN_SUBMISSION_WAIT_SETTLED'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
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

//! Bound, supervised verification and retry of environmental failures.
use super::*;
use crate::native_cargo::Mode as CargoMode;
use cortex_core::lifecycle::verification_repair;
use cortex_core::ports::CommandObservation;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

#[path = "verification_copy.rs"]
pub(crate) mod isolated;

pub(crate) const SERVICE_STOPPED: &str = "native_service_stopped";

tokio::task_local! {
    static SHUTDOWN: watch::Receiver<bool>;
}

pub(crate) fn shutdown_fence() -> Option<watch::Receiver<bool>> {
    SHUTDOWN.try_with(Clone::clone).ok()
}

pub(crate) fn admit_launch(
    stop: Option<&watch::Receiver<bool>>,
) -> CoreResult<Option<watch::Ref<'_, bool>>> {
    let guard = stop.map(watch::Receiver::borrow);
    if guard.as_ref().is_some_and(|stopping| **stopping) {
        return Err(CoreError::Refused(SERVICE_STOPPED));
    }
    Ok(guard)
}

pub(crate) fn check_shutdown() -> CoreResult<()> {
    admit_launch(shutdown_fence().as_ref()).map(drop)
}

pub(crate) async fn with_shutdown<F: std::future::Future>(
    stop: Option<watch::Receiver<bool>>,
    future: F,
) -> F::Output {
    match stop {
        Some(stop) => SHUTDOWN.scope(stop, future).await,
        None => future.await,
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BEFORE_DURABLE_START: std::sync::Arc<dyn Fn(&[String]) + Send + Sync>;
    pub(crate) static BEFORE_PROCESS_SPAWN: Box<dyn Fn(&std::process::Command) + Send + Sync>;
}

#[cfg(test)]
mod shutdown_admission_regressions {
    use super::*;

    #[test]
    fn shutdown_fence_rejects_launch_after_service_stop() {
        let (stop, _) = watch::channel(true);
        let receiver = stop.subscribe();
        let error = admit_launch(Some(&receiver)).expect_err("stopped service admitted launch");
        assert_eq!(error.code(), SERVICE_STOPPED);
    }

    #[test]
    fn shutdown_fence_allows_launch_before_service_stop() {
        let (stop, _) = watch::channel(false);
        let receiver = stop.subscribe();
        assert!(admit_launch(Some(&receiver)).is_ok());
    }

    use std::{path::PathBuf, sync::Arc, time::Duration};

    const TASK: &str = "verification-restart";
    const MARKERS: [&str; 3] = ["prefix-first", "prefix-second", "suffix"];

    /// A repository the verifier can bind, with a quiet, isolated Git config.
    fn fixture_git(checkout: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("/usr/bin/git")
            .current_dir(checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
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
    }

    struct Project(PathBuf);

    impl Project {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "cortex-verification-restart-{}",
                native_effects::identity().unwrap()
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(root.join("project")).unwrap();
            // The ordinary verifier grants existing ignored build directories.
            std::fs::create_dir(root.join("project/target")).unwrap();
            std::fs::create_dir(root.join("proc")).unwrap();
            std::fs::write(root.join("project/input"), "reviewed input\n").unwrap();
            std::fs::write(root.join("project/.gitignore"), "/target/\n").unwrap();
            std::fs::write(root.join("project/target/.keep"), "").unwrap();
            let checkout = root.join("project");
            fixture_git(&checkout, &["init", "-q"]);
            fixture_git(&checkout, &["add", "input", ".gitignore"]);
            fixture_git(&checkout, &["commit", "-qm", "Fixture"]);
            Self(root)
        }

        fn effects(&self) -> String {
            std::fs::read_to_string(self.0.join("project/target/restart-markers")).unwrap()
        }

        async fn open(&self) -> (Arc<crate::Service>, Arc<crate::native_runtime::Runtime>) {
            let service = crate::Service::bind_native(
                crate::Config {
                    runtime_dir: self.0.join("runtime"),
                    state_dir: self.0.join("state"),
                    allowed_root: self.0.clone(),
                    launch: crate::LaunchSpec::bare(),
                    request_timeout: Duration::from_secs(2),
                    shutdown_timeout: Duration::from_secs(2),
                    event_capacity: 32,
                },
                Arc::new(crate::native_runtime::UnqualifiedRoutes),
            )
            .await
            .unwrap();
            let registered = service
                .register(&self.0.join("project"), "Verifier fixture")
                .await
                .unwrap();
            let id = registered["projectId"].as_str().unwrap();
            service
                .activate_inner(id, &self.0.join("proc"))
                .await
                .unwrap();
            let runtime = service.state.lock().await.native[id].clone();
            (service, runtime)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn seed(host: &NativeHost, failed: bool) -> (OwnerEpoch, i64) {
        let owner = host
            .create(
                TASK.into(),
                "Verify across shutdown".into(),
                "fixture-owner".into(),
            )
            .await
            .unwrap();
        let digest = native_effects::observe(host.root.clone())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let mut commands = MARKERS.map(|marker| {
            [
                "/bin/sh",
                "-c",
                r#"printf 'effect:%s\n' "$1" | tee -a target/restart-markers"#,
                "restart-fixture",
                marker,
            ]
        });
        if failed {
            commands[1][2] = "printf 'effect:%s\\n' \"$1\" | tee -a target/restart-markers; exit 7";
        }
        let revision = recv(
            host.executor
                .write(move |db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id=?",
                        (
                            json!({"tasks":[],"verification":commands}).to_string(),
                            TASK,
                        ),
                    )?;
                    let revision = domain::task_tx(db, TASK)?.1;
                    lifecycle::event_tx(
                        db,
                        TASK,
                        "REVIEW_NOT_REQUIRED",
                        json!({"revision":revision,"revision_digest":digest}),
                    )?;
                    Ok(revision)
                })
                .unwrap(),
        )
        .await
        .unwrap();
        (owner, revision)
    }

    async fn seed_file_bound_checks(host: &NativeHost) -> (OwnerEpoch, i64) {
        let (owner, revision) = seed(host, false).await;
        let mut snapshot = completion::EvidenceSnapshot::default();
        let paths = vec!["input".to_owned()];
        snapshot.task_files = crate::native_change_set::identify(
            &host.root,
            paths.iter().cloned().collect(),
        );
        let digest = completion::task_files_digest(&paths, &snapshot).unwrap();
        recv(host.executor.write(move |db| {
            let plan = json!({"tasks":[],"verification":[
                ["/usr/bin/grep","-q","^1$","first"],
                ["/usr/bin/grep","-q","^2$","second"]
            ]});
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id=?", (plan.to_string(), TASK))?;
            let result = json!({"verdict":"APPROVE","report_ref":"fixture-review","review_digest":digest});
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?1,?2,'review','worker-code-reviewer','Review','[]','[]','review','completed','fixture-review-assignment',?3)",
                (TASK, revision, result.to_string()),
            )?;
            lifecycle::event_tx(db, TASK, "REVIEW_PACKET", json!({
                "assignment_ref":"fixture-review-assignment","binding":{"kind":"task_files","paths":paths}
            }))?;
            lifecycle::event_tx(db, TASK, "WORKER_COMPLETED", json!({
                "assignment_ref":"fixture-review-assignment","result":result
            }))?;
            Ok(())
        }).unwrap()).await.unwrap();
        (owner, revision)
    }

    fn scoped_project() -> Project {
        let project = Project::new();
        let checkout = project.0.join("project");
        std::fs::write(checkout.join("first"), "1\n").unwrap();
        std::fs::write(checkout.join("second"), "2\n").unwrap();
        std::fs::write(checkout.join("unrelated"), "original\n").unwrap();
        fixture_git(&checkout, &["add", "first", "second", "unrelated"]);
        fixture_git(&checkout, &["commit", "-qm", "Scoped fixtures"]);
        project
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_drift_rechecks_only_the_changed_input() {
        let project = scoped_project();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let (owner, revision) = seed_file_bound_checks(host).await;
        let first = host.root.join("first");
        let result = BEFORE_DURABLE_START.scope(
            Arc::new(move |argv| {
                if argv.last().is_some_and(|path| path == "second") {
                    std::fs::write(&first, "1\nchanged\n").unwrap();
                }
            }),
            host.verify_plan(TASK, &owner, revision),
        ).await.unwrap();
        assert!(matches!(result, Verified::Replanned));
        let initial = events(host, "NATIVE_COMMAND_STARTED").await;
        assert_eq!(initial.len(), 2);
        assert!(events(host, "VERIFICATION_PASSED").await.is_empty());
        host.verify_plan(TASK, &owner, revision).await.unwrap();
        let starts = events(host, "NATIVE_COMMAND_STARTED").await;
        assert_eq!(starts.len(), 3);
        assert_eq!(starts[2]["argv"][3], "first");
        let pass = events(host, "VERIFICATION_PASSED").await;
        assert_eq!(pass.len(), 1);
        assert_eq!(pass[0]["checks"][0]["receipt_ref"], starts[2]["ref"]);
        assert_eq!(pass[0]["checks"][1]["receipt_ref"], initial[1]["ref"]);
        service.stop().await.unwrap();
        release_service(service, runtime).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_restart_keeps_settled_prefix_across_unrelated_checkout_drift() {
        let project = scoped_project();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let (owner, revision) = seed_file_bound_checks(host).await;
        let (block, reached, release) = gate();
        let shutdown = tokio::spawn(quiesce_at_gate(service.clone(), reached, release));
        let result = BEFORE_DURABLE_START.scope(
            Arc::new(move |argv| {
                if argv.last().is_some_and(|path| path == "second") {
                    block();
                }
            }),
            host.verify_plan(TASK, &owner, revision),
        ).await;
        shutdown.await.unwrap();
        assert_eq!(result.err().unwrap().code(), SERVICE_STOPPED);
        let initial = events(host, "NATIVE_COMMAND_STARTED").await;
        assert_eq!(initial.len(), 1);
        release_service(service, runtime).await;
        std::fs::write(project.0.join("project/unrelated"), "changed\n").unwrap();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let pass = wait_for_event(host, "VERIFICATION_PASSED").await;
        let starts = events(host, "NATIVE_COMMAND_STARTED").await;
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[1]["argv"][3], "second");
        assert_eq!(pass[0]["checks"][0]["receipt_ref"], initial[0]["ref"]);
        assert!(events(host, "NATIVE_RECOVERY_REQUIRED").await.is_empty());
        service.stop().await.unwrap();
        release_service(service, runtime).await;
    }

    fn gate() -> (
        impl Fn() + Send + Sync + 'static,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, reached) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let gate = std::sync::Mutex::new(Some((entered, blocked)));
        (
            move || {
                let (entered, blocked) = gate.lock().unwrap().take().expect("suffix tried twice");
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(30)).unwrap();
            },
            reached,
            release,
        )
    }

    async fn quiesce_at_gate(
        service: Arc<crate::Service>,
        reached: tokio::sync::oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    ) {
        tokio::time::timeout(Duration::from_secs(30), reached)
            .await
            .unwrap()
            .unwrap();
        let mut stop = service.runtime_shutdown.subscribe();
        let shutdown = tokio::spawn(async move { service.stop().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(10), stop.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
        shutdown.await.unwrap();
    }

    async fn events(host: &NativeHost, kind: &'static str) -> Vec<Value> {
        task_events(host, TASK, kind).await
    }

    async fn task_events(host: &NativeHost, task: &'static str, kind: &'static str) -> Vec<Value> {
        recv(
            host.executor
                .read(move |db| {
                    let mut query = db.prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id"
            )?;
                    let rows = query.query_map((task, kind), |row| row.get::<_, String>(0))?;
                    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
                })
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settled_verification_rechecks_once_before_the_next_decision() {
        for failed in [false, true] {
            let project = Project::new();
            let (service, runtime) = project.open().await;
            let host = &runtime.host;
            let (owner, _) = seed(host, failed).await;
            let advance = || host.advance_step(TASK.into(), owner.clone(), true);

            assert_eq!(advance().await.unwrap(), json!({"recheck":true}));
            let passes = events(host, "VERIFICATION_PASSED").await;
            let failures = events(host, "VERIFICATION_FAILED").await;
            assert_eq!(passes.len(), usize::from(!failed));
            assert_eq!(failures.len(), usize::from(failed));
            if failed {
                assert!(failures[0]["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|check| check["exit_code"] == 7));
            }
            let starts = events(host, "NATIVE_COMMAND_STARTED").await;
            assert!(!starts.is_empty());
            let effects = project.effects();
            let next = if failed {
                json!({"state":"PLANNING"})
            } else {
                json!({"state":"RECONCILING","coordinator":true})
            };
            for _ in 0..2 {
                assert_eq!(advance().await.unwrap(), next);
            }
            assert_eq!(events(host, "VERIFICATION_PASSED").await, passes);
            assert_eq!(events(host, "VERIFICATION_FAILED").await, failures);
            assert_eq!(events(host, "NATIVE_COMMAND_STARTED").await, starts);
            assert_eq!(project.effects(), effects);
            assert!(events(host, "USER_QUESTION_REQUESTED").await.is_empty());

            service.stop().await.unwrap();
            release_service(service, runtime).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_verification_records_the_copy_used_by_the_real_command() {
        let project = Project::new();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let (owner, _) = seed(host, false).await;
        recv(
            host.executor
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
                        (
                            json!({"tasks":[],"verification":[["/usr/bin/wc","-l","input"]]})
                                .to_string(),
                            TASK,
                        ),
                    )?;
                    Ok(())
                })
                .unwrap(),
        )
        .await
        .unwrap();
        host.advance_step(TASK.into(), owner, true).await.unwrap();
        let results = events(host, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(results.len(), 1);
        let receipt = &results[0]["receipt"];
        assert_eq!(receipt["observation"]["exit_code"], 0, "{receipt}");
        let evidence = &receipt["source_evidence"];
        assert_eq!(evidence["kind"], "isolated_file_copy");
        assert!(evidence["inputs"]["input"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{:x}", Sha256::digest(b"reviewed input\n"))));
        let cwd = std::path::Path::new(evidence["execution_cwd"].as_str().unwrap());
        assert!(cwd.starts_with(project.0.join("project/.tmp")));
        assert!(!cwd.exists());
        assert_eq!(evidence["cleanup_confirmed"], true);
        assert_eq!(events(host, "VERIFICATION_PASSED").await.len(), 1);
        let result = recv(
            host.executor
                .read(|db| crate::native_owner_controls::checks(db, TASK))
                .unwrap(),
        )
        .await
        .unwrap();
        assert!(receipt["rerun_checkout_digest"].is_string());
        assert_eq!(result["digest"], receipt["rerun_checkout_digest"]);
        assert_eq!(result["checks"][0]["outcome"], "passed");
        service.stop().await.unwrap();
        release_service(service, runtime).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_verification_reserves_the_checkout_before_following_a_link() {
        let project = Project::new();
        std::os::unix::fs::symlink("input", project.0.join("project/linked-input")).unwrap();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let (owner, _) = seed(host, false).await;
        recv(host.executor.write(|db| {
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id=?", (
                json!({"tasks":[],"verification":[["/usr/bin/wc","-l","linked-input"]]}).to_string(),
                TASK,
            ))?;
            Ok(())
        }).unwrap()).await.unwrap();
        host.advance_step(TASK.into(), owner.clone(), true)
            .await
            .unwrap();
        assert_eq!(events(host, "SCOPED_VERIFICATION_FALLBACK").await.len(), 1);
        assert!(events(host, "NATIVE_COMMAND_STARTED").await.is_empty());
        host.advance_step(TASK.into(), owner, true).await.unwrap();
        let results = events(host, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(results.len(), 1);
        let receipt = &results[0]["receipt"];
        assert_eq!(receipt["source_evidence"]["kind"], "live_checkout");
        assert_eq!(receipt["observation"]["exit_code"], 0);
        assert_eq!(events(host, "VERIFICATION_PASSED").await.len(), 1);
        service.stop().await.unwrap();
        release_service(service, runtime).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verification_backoff_does_not_launch_a_check_or_request_a_decision() {
        let project = Project::new();
        let (service, runtime) = project.open().await;
        let host = &runtime.host;
        let (owner, _) = seed(host, false).await;
        recv(
            host.executor
                .write(|db| {
                    let argv: String = db.query_row(
                        "SELECT json_extract(plan_json,'$.verification[0]') FROM runtime_tasks
                         WHERE task_id=?",
                        [TASK],
                        |row| row.get(0),
                    )?;
                    completion::record_verification_wait_tx(
                        db,
                        TASK,
                        &serde_json::from_str(&argv)?,
                        "incomplete",
                        &json!([]),
                        unix_now()?,
                        completion::VerificationRetryEvidence {
                            deterministic: None,
                            remaining_commands: &[],
                        },
                    )
                })
                .unwrap(),
        )
        .await
        .unwrap();

        // Observe the wait via the non-polling advance entry, without sleeping
        // through backoff or making a real verifier fail for this fixture.
        for _ in 0..2 {
            let step = host.advance(TASK.into(), owner.clone()).await.unwrap();
            assert_eq!(step["state"], "VERIFYING");
            assert_eq!(step["verificationWait"], true);
            assert_eq!(step["recheck"], false);
            assert!(step["retryInSeconds"].as_u64().unwrap() > 0);
        }
        assert_eq!(events(host, "VERIFICATION_ENVIRONMENT_WAIT").await.len(), 1);
        for kind in [
            "NATIVE_COMMAND_STARTED",
            "VERIFICATION_PASSED",
            "VERIFICATION_FAILED",
            "USER_QUESTION_REQUESTED",
        ] {
            assert!(events(host, kind).await.is_empty(), "{kind}");
        }
        assert!(!project.0.join("project/target/restart-markers").exists());

        service.stop().await.unwrap();
        release_service(service, runtime).await;
    }

    async fn start_and_stop(
        service: Arc<crate::Service>,
        host: &NativeHost,
        spawn_boundary: bool,
        failed: bool,
    ) {
        let (owner, revision) = seed(host, failed).await;
        let (block, reached, release) = gate();
        let verify = host.verify_plan(TASK, &owner, revision);
        let verify = async {
            if spawn_boundary {
                BEFORE_PROCESS_SPAWN
                    .scope(
                        Box::new(move |cmd| {
                            if cmd.get_args().any(|arg| arg == MARKERS[2]) {
                                block();
                            }
                        }),
                        verify,
                    )
                    .await
            } else {
                BEFORE_DURABLE_START
                    .scope(
                        Arc::new(move |argv| {
                            if argv.iter().any(|arg| arg == MARKERS[2]) {
                                block();
                            }
                        }),
                        verify,
                    )
                    .await
            }
        };
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let spawned = observed.clone();
        let verify = native_effects::PROCESS_SPAWN_OBSERVER.scope(
            Box::new(move |cmd| {
                for arg in cmd.get_args() {
                    if MARKERS.iter().any(|marker| arg == *marker) {
                        spawned
                            .lock()
                            .unwrap()
                            .push(arg.to_str().unwrap().to_owned());
                    }
                }
            }),
            verify,
        );
        // The spawn hook parks the verifier's polling thread. Drive shutdown in a
        // separate task so it can close the watch and release either gate.
        let shutdown = tokio::spawn(quiesce_at_gate(service, reached, release));
        let outcome = verify.await;
        shutdown.await.unwrap();
        assert_eq!(
            outcome.err().expect("verification ignored quiesce").code(),
            SERVICE_STOPPED
        );
        assert_eq!(*observed.lock().unwrap(), &MARKERS[..2]);
    }

    async fn release_service(
        service: Arc<crate::Service>,
        runtime: Arc<crate::native_runtime::Runtime>,
    ) {
        tokio::task::spawn_blocking(move || drop((runtime, service)))
            .await
            .unwrap();
    }

    async fn wait_for_event(host: &NativeHost, kind: &'static str) -> Vec<Value> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let found = events(host, kind).await;
                if !found.is_empty() {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_fences_queued_durable_admission_and_replacement_runs_only_the_suffix() {
        let project = Project::new();
        let (service, outgoing) = project.open().await;
        start_and_stop(service.clone(), &outgoing.host, false, false).await;
        let starts = events(&outgoing.host, "NATIVE_COMMAND_STARTED").await;
        let finishes = events(&outgoing.host, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(starts.len(), 2);
        assert_eq!(finishes.len(), 2);
        assert_eq!(
            project.effects(),
            "effect:prefix-first\neffect:prefix-second\n"
        );
        let checkpoint_run = starts[0]["verificationRun"].as_str().unwrap().to_owned();
        let checkpoint: Value = recv(
            outgoing
                .host
                .executor
                .read(move |db| {
                    let raw: String = db.query_row(
                        "SELECT result_json FROM runtime_requests
                     WHERE task_id=? AND actor='native-verifier'
                       AND operation='native_verification_intent' AND request_key=?",
                        (TASK, checkpoint_run),
                        |row| row.get(0),
                    )?;
                    Ok(serde_json::from_str::<Value>(&raw)?["prefix"].clone())
                })
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(checkpoint.as_array().unwrap().len(), 2);
        for (i, marker) in MARKERS[..2].iter().enumerate() {
            assert_eq!(finishes[i]["receipt"]["tool_call_ref"], starts[i]["ref"]);
            assert_eq!(
                finishes[i]["receipt"]["observation"]["stdout"],
                format!("effect:{marker}\n")
            );
            assert_eq!(finishes[i]["receipt"]["observation"]["exit_code"], 0);
        }
        let run = starts[0]["verificationRun"].as_str().unwrap();
        assert_eq!(
            events(&outgoing.host, "NATIVE_VERIFICATION_INTERRUPTED").await,
            [json!({"run":run,"index":2,"reason":SERVICE_STOPPED})]
        );
        assert!(events(&outgoing.host, "VERIFICATION_PASSED")
            .await
            .is_empty());
        release_service(service, outgoing).await;

        let (service, incoming) = project.open().await;
        let pass = wait_for_event(&incoming.host, "VERIFICATION_PASSED").await;
        assert_eq!(pass.len(), 1);
        let all_starts = events(&incoming.host, "NATIVE_COMMAND_STARTED").await;
        let all_finishes = events(&incoming.host, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(all_starts.len(), 3);
        assert_eq!(all_finishes.len(), 3);
        assert_eq!(
            project.effects(),
            "effect:prefix-first\neffect:prefix-second\neffect:suffix\n"
        );
        assert_eq!(&all_starts[..2], &starts);
        assert_eq!(&all_finishes[..2], &finishes);
        assert_ne!(all_starts[2]["verificationRun"], run);
        assert_eq!(all_starts[2]["verificationIndex"], 2);
        assert_eq!(
            all_finishes[2]["receipt"]["tool_call_ref"],
            all_starts[2]["ref"]
        );
        assert_eq!(
            all_finishes[2]["receipt"]["observation"]["stdout"],
            "effect:suffix\n"
        );
        for (check, start) in pass[0]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&all_starts)
        {
            assert_eq!(check["receipt_ref"], start["ref"]);
        }
        assert_eq!(
            pass[0]["checks"].as_array().unwrap().len(),
            all_starts.len()
        );
        let run = run.to_owned();
        let retired = recv(
            incoming
                .host
                .executor
                .read(move |db| {
                    verification_request(
                        db,
                        TASK,
                        "native-verifier-finish",
                        "native_verification_finished",
                        &run,
                    )
                })
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(retired["outcome"], "unknown");
        service.stop().await.unwrap();
        release_service(service, incoming).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_after_verifier_admission_prevents_subprocess_spawn() {
        let project = Project::new();
        let (service, outgoing) = project.open().await;
        start_and_stop(service.clone(), &outgoing.host, true, false).await;
        let starts = events(&outgoing.host, "NATIVE_COMMAND_STARTED").await;
        let finishes = events(&outgoing.host, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(
            starts.len(),
            3,
            "the spawn gate must be after durable admission"
        );
        assert_eq!(finishes.len(), 3);
        assert_eq!(finishes[2]["receipt"]["tool_call_ref"], starts[2]["ref"]);
        assert_eq!(
            finishes[2]["receipt"]["observation"]["failure"],
            SERVICE_STOPPED
        );
        assert_eq!(finishes[2]["receipt"]["observation"]["complete"], false);
        assert_eq!(
            events(&outgoing.host, "NATIVE_VERIFICATION_INTERRUPTED")
                .await
                .len(),
            1
        );
        release_service(service, outgoing).await;

        let (service, incoming) = project.open().await;
        wait_for_event(&incoming.host, "NATIVE_RECOVERY_REQUIRED").await;
        assert_eq!(
            events(&incoming.host, "NATIVE_COMMAND_STARTED").await,
            starts
        );
        assert_eq!(
            events(&incoming.host, "NATIVE_COMMAND_FINISHED").await,
            finishes
        );
        assert_eq!(
            project.effects(),
            "effect:prefix-first\neffect:prefix-second\n"
        );
        assert!(events(&incoming.host, "VERIFICATION_PASSED")
            .await
            .is_empty());
        service.stop().await.unwrap();
        release_service(service, incoming).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_holds_stale_incomplete_and_failed_prefixes() {
        // A durable checkpoint the replacement must also refuse: its bounded
        // length, this run's exact identities and their verification order.
        for control in [
            "stale",
            "incomplete",
            "failed",
            "overlength",
            "unmatched",
            "reordered",
        ] {
            let project = Project::new();
            let (service, outgoing) = project.open().await;
            start_and_stop(service.clone(), &outgoing.host, false, control == "failed").await;
            let starts = events(&outgoing.host, "NATIVE_COMMAND_STARTED").await;
            let finishes = events(&outgoing.host, "NATIVE_COMMAND_FINISHED").await;
            assert_eq!(starts.len(), 2);
            assert_eq!(finishes.len(), 2);
            let key = format!("{}:1", starts[1]["verificationRun"].as_str().unwrap());
            match control {
                "failed" => assert_eq!(finishes[1]["receipt"]["observation"]["exit_code"], 7),
                "stale" | "incomplete" => {
                    recv(outgoing.host.executor.write(move |db| {
                        let patch = if control == "stale" {
                            json!({"observed_checkout_digest":"different-inputs"})
                        } else {
                            json!({"observation":{"complete":false}})
                        };
                        assert_eq!(db.execute("UPDATE runtime_requests SET result_json=json_patch(result_json,?1)
                            WHERE task_id=?2 AND actor='native-verifier-output' AND request_key=?3",
                            (patch.to_string(), TASK, key))?, 1);
                        Ok(())
                    }).unwrap()).await.unwrap();
                }
                _ => {
                    let run = starts[0]["verificationRun"].as_str().unwrap().to_owned();
                    let retained = |index: usize| format!("{run}:{index}");
                    // Serialized from the production type so these controls reach
                    // the durable length, identity and order guards instead of
                    // failing JSON decoding before the validation under test.
                    let checkpoint: Vec<(usize, String)> = match control {
                        "overlength" => (0..4).map(|index| (index, retained(index))).collect(),
                        "unmatched" => (0..3).map(|index| (index, retained(index))).collect(),
                        _ => vec![(1, retained(1)), (0, retained(0))],
                    };
                    let serialized = serde_json::to_string(&checkpoint).unwrap();
                    recv(outgoing.host.executor.write(move |db| {
                        assert_eq!(db.execute(
                            "UPDATE runtime_requests SET result_json=json_set(result_json,'$.prefix',json(?1))
                             WHERE task_id=?2 AND actor='native-verifier'
                               AND operation='native_verification_intent' AND request_key=?3",
                            (&serialized, TASK, run.as_str()),
                        )?, 1);
                        let stored: String = db.query_row(
                            "SELECT json_extract(result_json,'$.prefix') FROM runtime_requests
                             WHERE task_id=?1 AND actor='native-verifier'
                               AND operation='native_verification_intent' AND request_key=?2",
                            (TASK, run.as_str()),
                            |row| row.get(0),
                        )?;
                        let stored: Vec<(usize, String)> = serde_json::from_str(&stored)
                            .expect("the persisted prefix must decode as the production type");
                        assert_eq!(stored, checkpoint, "{control}");
                        Ok(())
                    }).unwrap()).await.unwrap();
                }
            }
            release_service(service, outgoing).await;

            let (service, incoming) = project.open().await;
            let recovery = wait_for_event(&incoming.host, "NATIVE_RECOVERY_REQUIRED").await;
            assert_eq!(
                recovery.last().unwrap()["reason"],
                "native_verification_outcome_unknown",
                "{control}"
            );
            assert_eq!(
                events(&incoming.host, "NATIVE_COMMAND_STARTED").await,
                starts,
                "{control}"
            );
            assert_eq!(
                events(&incoming.host, "NATIVE_COMMAND_FINISHED").await,
                finishes,
                "{control}"
            );
            assert_eq!(
                project.effects(),
                "effect:prefix-first\neffect:prefix-second\n",
                "{control}"
            );
            assert!(
                events(&incoming.host, "VERIFICATION_PASSED")
                    .await
                    .is_empty(),
                "{control}"
            );
            service.stop().await.unwrap();
            release_service(service, incoming).await;
        }
    }

    const MIXED_TASK: &str = "verification-restart-mixed";
    const MIXED: [&str; 4] = ["prefix-first", "prefix-second", "middle", "suffix"];
    const MARKER_SCRIPT: &str = r#"printf 'effect:%s\n' "$1" | tee -a target/restart-markers"#;

    /// A project the runtime opens directly, so each pass is driven by this test
    /// and its durable-start boundary can be interrupted deterministically.
    fn mixed_project() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "cortex-verification-mixed-{}",
            native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        // The ordinary verifier grants existing ignored build directories.
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/.keep"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "/target/\n").unwrap();
        std::fs::write(root.join("input"), "reviewed input\n").unwrap();
        fixture_git(&root, &["init", "-q"]);
        fixture_git(&root, &["add", "input", ".gitignore"]);
        fixture_git(&root, &["commit", "-qm", "Fixture"]);
        root
    }

    async fn open_mixed_runtime(root: PathBuf) -> Arc<crate::native_runtime::Runtime> {
        Arc::new(
            tokio::task::spawn_blocking(move || {
                crate::native_runtime::Runtime::open(
                    &root,
                    MIXED_TASK,
                    Arc::new(crate::native_runtime::UnqualifiedRoutes),
                )
                .unwrap()
            })
            .await
            .unwrap(),
        )
    }

    async fn close_mixed_runtime(runtime: Arc<crate::native_runtime::Runtime>) {
        runtime.shutdown().await;
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    fn mixed_effects(root: &std::path::Path) -> String {
        std::fs::read_to_string(root.join("target/restart-markers")).unwrap()
    }

    /// A reviewed task whose four checks each append one marker, in plan order.
    async fn seed_mixed(host: &NativeHost, root: &std::path::Path) -> OwnerEpoch {
        let digest = native_effects::observe(root.to_owned())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let commands: Vec<Value> = MIXED
            .iter()
            .map(|marker| json!(["/bin/sh", "-c", MARKER_SCRIPT, "restart-fixture", marker]))
            .collect();
        host.executor
            .publication(move |store| {
                let owner = cortex_core::lifecycle::TaskMachine::new(store).create(
                    MIXED_TASK,
                    "Verify a mixed checkpoint",
                    "fixture-owner",
                )?;
                store.write(|db| {
                    let publish = json!({"id":"publish","statement":"Publish the artifact",
                        "deferred":"After preparation verification","after_verification":true});
                    let plan = json!({
                        "tasks":[{"id":"next","delivers":["prepare"]}],
                        "outcomes":[{"id":"prepare","statement":"Prepare the artifact"}, publish],
                        "verification_requires_outcomes":["prepare"],
                        "verification":commands
                    });
                    db.execute(
                        "UPDATE runtime_tasks SET state='VERIFYING',revision=1,plan_json=? WHERE task_id=?",
                        (plan.to_string(), MIXED_TASK),
                    )?;
                    db.execute(
                        "INSERT INTO runtime_nodes VALUES (?1,1,'next','worker-devops-engineer','Work','[]','[\"src\"]','execution','pending',NULL,NULL)",
                        [MIXED_TASK],
                    )?;
                    db.execute(
                        "UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id=? AND node_id='next'",
                        [MIXED_TASK],
                    )?;
                    let result = json!({"verdict":"APPROVE","report_ref":"fixture-review","project_digest":digest});
                    db.execute(
                        "INSERT INTO runtime_nodes VALUES (?1,1,'review','worker-code-reviewer','Review','[]','[]','review','completed','fixture-review-assignment',?2)",
                        (MIXED_TASK, result.to_string()),
                    )?;
                    lifecycle::event_tx(
                        db,
                        MIXED_TASK,
                        "WORKER_COMPLETED",
                        json!({"assignment_ref":"fixture-review-assignment","result":result}),
                    )?;
                    lifecycle::event_tx(
                        db,
                        MIXED_TASK,
                        "OUTCOMES_AWAITING_VERIFICATION",
                        json!({"revision":1,"report_ref":"fixture-review","outcomes":[publish]}),
                    )?;
                    Ok(())
                })?;
                Ok(owner)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap()
    }

    /// Interrupt the next pass exactly before it would admit `marker`: every
    /// earlier command of that pass stays a durable, settled prefix.
    async fn interrupt_before(
        runtime: &Arc<crate::native_runtime::Runtime>,
        owner: &OwnerEpoch,
        marker: &'static str,
    ) {
        let shutdown = runtime.host.shutdown.clone();
        let step = BEFORE_DURABLE_START
            .scope(
                Arc::new(move |argv: &[String]| {
                    if argv.iter().any(|arg| arg == marker) {
                        shutdown.send_replace(true);
                    }
                }),
                runtime
                    .host
                    .advance_step(MIXED_TASK.into(), owner.clone(), false),
            )
            .await;
        assert_eq!(
            step.err()
                .expect("the pass was not interrupted before its next command")
                .code(),
            SERVICE_STOPPED
        );
    }

    async fn checkpoint(runtime: &Arc<crate::native_runtime::Runtime>, run: String) -> Value {
        recv(
            runtime
                .host
                .executor
                .read(move |db| {
                    let raw: String = db.query_row(
                        "SELECT result_json FROM runtime_requests WHERE task_id=?1 AND actor='native-verifier'
                           AND operation='native_verification_intent' AND request_key=?2",
                        (MIXED_TASK, run),
                        |row| row.get(0),
                    )?;
                    Ok(serde_json::from_str::<Value>(&raw)?["prefix"].clone())
                })
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_interruption_continues_a_mixed_checkpoint_with_only_the_new_suffix() {
        let root = mixed_project();
        let runtime = open_mixed_runtime(root.clone()).await;
        let owner = seed_mixed(&runtime.host, &root).await;

        // First pass: two settled commands, then a stop before the third.
        interrupt_before(&runtime, &owner, MIXED[2]).await;
        let first_starts = task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_STARTED").await;
        let first_finishes =
            task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(first_starts.len(), 2);
        assert_eq!(first_finishes.len(), 2);
        let run = first_starts[0]["verificationRun"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            checkpoint(&runtime, run.clone()).await,
            json!([[0, format!("{run}:0")], [1, format!("{run}:1")]])
        );
        assert_eq!(
            mixed_effects(&root),
            "effect:prefix-first\neffect:prefix-second\n"
        );
        assert_eq!(
            task_events(&runtime.host, MIXED_TASK, "NATIVE_VERIFICATION_INTERRUPTED").await,
            [json!({"run":run,"index":2,"reason":SERVICE_STOPPED})]
        );
        close_mixed_runtime(runtime).await;

        // Second pass: the replacement keeps the retained prefix, runs one new
        // command and is interrupted again, so the writer durably checkpoints a
        // legitimate mixed list of earlier-run keys followed by its own key.
        let runtime = open_mixed_runtime(root.clone()).await;
        interrupt_before(&runtime, &owner, MIXED[3]).await;
        let starts = task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_STARTED").await;
        let finishes = task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(&starts[..2], &first_starts[..]);
        assert_eq!(&finishes[..2], &first_finishes[..]);
        assert_eq!(starts.len(), 3);
        let next_run = starts[2]["verificationRun"].as_str().unwrap().to_owned();
        assert_ne!(next_run, run);
        assert_eq!(
            checkpoint(&runtime, next_run.clone()).await,
            json!([
                [0, format!("{run}:0")],
                [1, format!("{run}:1")],
                [2, format!("{next_run}:2")]
            ])
        );
        assert_eq!(
            mixed_effects(&root),
            "effect:prefix-first\neffect:prefix-second\neffect:middle\n"
        );
        close_mixed_runtime(runtime).await;

        // Third pass: reconciliation must accept that mixed checkpoint and run
        // only the genuinely missing suffix, once.
        let runtime = open_mixed_runtime(root.clone()).await;
        let decision = tokio::time::timeout(
            Duration::from_secs(120),
            runtime
                .host
                .advance_step(MIXED_TASK.into(), owner.clone(), false),
        )
        .await
        .expect("replacement did not reach a durable decision");
        let pass = task_events(&runtime.host, MIXED_TASK, "VERIFICATION_PASSED").await;
        assert_eq!(
            pass.len(),
            1,
            "the mixed checkpoint was not continued: {decision:?}"
        );
        assert!(
            task_events(&runtime.host, MIXED_TASK, "NATIVE_RECOVERY_REQUIRED")
                .await
                .is_empty()
        );
        let all_starts = task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_STARTED").await;
        let all_finishes = task_events(&runtime.host, MIXED_TASK, "NATIVE_COMMAND_FINISHED").await;
        assert_eq!(all_starts.len(), 4);
        assert_eq!(all_finishes.len(), 4);
        assert_eq!(&all_starts[..3], &starts[..]);
        assert_eq!(&all_finishes[..3], &finishes[..]);
        assert_eq!(
            all_starts
                .iter()
                .map(|start| start["verificationIndex"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        let last_run = all_starts[3]["verificationRun"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(all_starts[..3]
            .iter()
            .all(|start| start["verificationRun"] != json!(last_run)));
        for (finish, start) in all_finishes.iter().zip(&all_starts) {
            assert_eq!(finish["receipt"]["tool_call_ref"], start["ref"]);
        }
        assert_eq!(
            mixed_effects(&root),
            "effect:prefix-first\neffect:prefix-second\neffect:middle\neffect:suffix\n"
        );
        let checks = pass[0]["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 4);
        for (check, start) in checks.iter().zip(&all_starts) {
            assert_eq!(check["receipt_ref"], start["ref"]);
        }
        close_mixed_runtime(runtime).await;
        std::fs::remove_dir_all(&root).unwrap();
    }
}

fn deterministic_write_denial(
    receipt: &Value,
    environment: Option<&str>,
    checkout_digest: Option<&str>,
) -> Option<String> {
    let digest = checkout_digest?;
    let observation = &receipt["observation"];
    if environment != Some("verification_output_write_denied")
        || observation["complete"] != true
        || observation["output_truncated"] != false
    {
        return None;
    }
    completion::verifier_output_write_diagnostic(observation)?;
    let mut diagnostics: Vec<_> = ["stdout", "stderr"]
        .into_iter()
        .filter_map(|field| observation[field].as_str())
        .flat_map(str::lines)
        .filter(|line| line.contains("error TS5033:"))
        .collect();
    diagnostics.sort_unstable();
    diagnostics.dedup();
    let evidence = json!([
        receipt["revision_digest"],
        receipt["checkout"],
        receipt["source_evidence"]["kind"],
        digest,
        diagnostics,
    ]);
    Some(format!(
        "{:x}",
        Sha256::digest(evidence.to_string().as_bytes())
    ))
}

/// Immutable authority for one driver-owned verification run. The scheduling
/// mutex is released, so every state-changing transaction must revalidate it.
pub(crate) struct VerificationIntent {
    pub(crate) run: String,
    pub(crate) checkout_digest: Option<String>,
    pub(crate) isolated_inputs: Option<std::collections::BTreeMap<String, String>>,
    revision: i64,
    plan: String,
    authority: (Option<i64>, Option<i64>, String),
    checkout: cortex_core::workspace::worktrees::ExecutionCheckout,
}

impl VerificationIntent {
    pub(crate) fn check(
        &self,
        db: &rusqlite::Connection,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<()> {
        ownership::check_tx(db, task, owner)?;
        if domain::task_tx(db, task)? != (TaskState::Verifying, self.revision)
            || lifecycle::automatic::held(db, task)?
        {
            return Err(CoreError::Refused("verification_intent_missing"));
        }
        let plan: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        let active: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?1 AND actor='native-verifier'
                AND request_key=?2 AND operation='native_verification_intent'
                AND NOT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?1 AND actor='native-verifier-finish'
                    AND request_key=?2 AND operation='native_verification_finished'))",
            (task, &self.run), |r| r.get(0))?;
        if !active
            || plan != self.plan
            || completion::verification_authority(db, task)? != self.authority
        {
            return Err(CoreError::Refused("verification_intent_missing"));
        }
        if !cortex_core::workspace::worktrees::receipt_matches(
            db,
            task,
            &self.checkout.evidence(owner.epoch).unwrap_or(Value::Null),
            true,
        )? {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        if scheduler::policy::review_writer_tx(db, task)?.is_some() {
            return Err(CoreError::Refused("verification_checkout_busy"));
        }
        Ok(())
    }

    pub(crate) fn check_observation(
        &self,
        db: &rusqlite::Connection,
        task: &str,
        snapshot: &completion::EvidenceSnapshot,
    ) -> CoreResult<()> {
        if !completion::verification_observation_matches(db, task, snapshot, &self.authority.2)? {
            return Err(CoreError::Refused("verification_review_revision_changed"));
        }
        Ok(())
    }

    pub(crate) fn check_checkout(
        &self,
        checkout: &cortex_core::workspace::worktrees::ExecutionCheckout,
        epoch: i64,
    ) -> CoreResult<()> {
        if self.checkout.path() != checkout.path()
            || self.checkout.evidence(epoch) != checkout.evidence(epoch)
        {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        Ok(())
    }
}

impl NativeHost {
    /// Runs the plan's verification commands once on the reviewed binding and records
    /// the outcome. An environmental outcome (`completion::verifier_environment`) is
    /// rerun once by the runtime itself (`VERIFICATION_RERUN`, no model call); if it
    /// fails the same way again, the verification becomes the runtime's own wait
    /// (`VERIFICATION_ENVIRONMENT_WAIT`, no replan and no ladder rung) and is run again
    /// after bounded backoff, after which the runtime asks the owner one question.
    /// A repeated write-denied diagnostic on unchanged inputs stops automatic retries.
    /// One exclusive retry is reserved for deadline and memory signals. A named
    /// test failure keeps its first receipt for QA. After targeted verification repair
    /// the previously failed commands run first and a repeated failure among them ends the
    /// run; the full set must still pass. A real failure stays a failure; nothing
    /// unverified is recorded as passed.
    pub(super) async fn verify_plan(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Verified> {
        let stop = self.shutdown.subscribe();
        admit_launch(Some(&stop)).map(drop)?;
        // A verification waiting for its environment is not run, nor the project
        // observed, before its recheck is due.
        let (t, o) = (task.to_owned(), owner.clone());
        let Some(wait) = recv(
            self.executor
                .read_store(move |store| store.verification_entry(&t, &o, revision))?,
        )
        .await?
        else {
            return Ok(Verified::Recorded);
        };
        let now = unix_now()?;
        let rechecking = match &wait {
            Some(w) => {
                let due = w["retry_not_before"].as_f64().unwrap_or(0.0);
                if due > now {
                    return Ok(Verified::Waiting(std::time::Duration::from_secs_f64(
                        due - now,
                    )));
                }
                true
            }
            None => false,
        };
        let started = std::time::Instant::now();
        let result = with_shutdown(
            Some(stop),
            self.run_verification(task, owner, revision, rechecking),
        )
        .await;
        let outcome = match &result {
            Ok(Verified::Waiting(_) | Verified::CheckoutBlocked | Verified::Replanned) => {
                cortex_core::observability::Outcome::Waiting
            }
            _ => crate::native_timing::outcome(&result),
        };
        crate::native_timing::record(
            &self.executor,
            task,
            cortex_core::observability::Scope::Task,
            cortex_core::observability::Category::VerificationRun,
            outcome,
            started.elapsed(),
        )
        .await;
        result
    }

    async fn run_verification(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
        rechecking: bool,
    ) -> CoreResult<Verified> {
        check_shutdown()?;
        let started = std::time::Instant::now();
        // One observation anchors preflight, the recorded intent, every post-command
        // drift check and the final record. The binding is either reviewed content or
        // the content observed when accepting an explicit owner finish choice.
        let checkout = self.execution_checkout(task, owner).await?;
        let root = checkout.path().to_owned();
        let mut e = native_effects::observe(root.clone()).await?;
        e.checkout_evidence = checkout.evidence(owner.epoch);
        crate::native_change_set::bind_task_files(&self.executor, &root, task, &mut e).await?;
        let e = std::sync::Arc::new(e);
        let t = task.to_owned();
        let candidate = recv(self.executor.read(move |db| {
            if scheduler::policy::scoped_verification_inputs(db, &t)?.is_none()
                || scheduler::policy::scoped_verification_fallback(db, &t, revision)?
            {
                return Ok(None);
            }
            let plan: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [&t],
                |row| row.get(0),
            )?;
            Ok(Some(completion::verification_commands(
                db,
                &t,
                &serde_json::from_str(&plan)?,
            )?))
        })?)
        .await?;
        let copy_commands = match candidate {
            Some(commands) if isolated::available(root.clone(), &commands).await => Some(commands),
            _ => None,
        };
        let digest = if e.incomplete || e.metadata_only || e.cap_reached {
            None
        } else {
            e.project_digest.clone()
        };
        let t = task.to_owned();
        let o = owner.clone();
        let intent_digest = digest.clone();
        let preflight = std::sync::Arc::clone(&e);
        let intent_checkout = checkout.clone();
        let run = format!("verify-{}", native_effects::identity()?);
        let shutdown = shutdown_fence();
        let intent = recv(self.executor.write(move |db| {
            let _admitted = admit_launch(shutdown.as_ref())?;
            ownership::check_tx(db, &t, &o)?;
            if domain::task_tx(db, &t)? != (TaskState::Verifying, revision)
                || lifecycle::automatic::held(db, &t)?
            {
                return Ok(None);
            }
            if scheduler::policy::review_writer_tx(db, &t)?.is_some() {
                return Err(CoreError::Refused("verification_checkout_busy"));
            }
            match completion::verification_preflight_tx(db, &t, &preflight) {
                Err(e) if e.code() == "verification_review_revision_changed" => {
                    completion::review_changed_checkout_tx(db, &t, &preflight)?;
                    return Ok(None);
                }
                result => result?,
            }
            // A sprint planning task without commands: the runtime verifies its reviewed plan.
            if lifecycle::sprint_planning::uses_runtime_verification(db, &t)? {
                lifecycle::sprint_planning::verify_tx(db, &t)?;
                return Ok(None);
            }
            let p: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [&t],
                |r| r.get(0),
            )?;
            let commands =
                completion::verification_commands(db, &t, &serde_json::from_str::<Value>(&p)?)?;
            let bound = completion::current_binding_digest(db, &t, &preflight)?;
            let authority = completion::verification_authority(db, &t)?;
            let mut isolated_inputs = None;
            if !scheduler::policy::scoped_verification_fallback(db, &t, revision)? {
                if let Some(paths) = scheduler::policy::scoped_verification_inputs(db, &t)? {
                    if copy_commands.as_ref() == Some(&commands) && intent_digest.is_some() {
                        isolated_inputs = paths.into_iter().map(|path| {
                            let state = preflight.task_files.get(&path)?;
                            (state.starts_with("file:") && preflight.verification_files.contains_key(&path))
                                .then(|| (path, state.clone()))
                        }).collect::<Option<std::collections::BTreeMap<_, _>>>();
                    }
                    if isolated_inputs.is_none() {
                        lifecycle::event_tx(db, &t, "SCOPED_VERIFICATION_FALLBACK",
                            json!({"revision":revision,"reason":"isolated_verification_unavailable"}))?;
                        // Commit the full reservation before retrying admission.
                        // Any disjoint writer admitted earlier must first settle.
                        return Ok(None);
                    }
                }
            }
            let mut retained = json!({
                "revision":revision,"digest":intent_digest,"binding_digest":bound,
                "review_event":authority.0,"owner_close_event":authority.1,"owner_epoch":o.epoch,
                "checkout":intent_checkout.evidence(o.epoch),"cwd":intent_checkout.path(),
                "plan_digest":format!("{:x}", Sha256::digest(p.as_bytes())),
                "commands":commands
            });
            if let Some(inputs) = &isolated_inputs {
                retained["isolated_inputs"] = json!(inputs);
                retained["scoped_copy"] = json!(true);
            }
            let carried = carried_isolated_checks(db, &t, &retained)?;
            let mut carried_failure = false;
            for (_, key) in &carried {
                let check = verification_request(
                    db, &t, "runtime-verifier", "verification_command", key,
                )?;
                carried_failure |= check["exit_code"] != 0;
            }
            if !carried.is_empty() {
                retained["carried"] = json!(carried);
            }
            // A targeted verification repair runs its previously failed commands first.
            let first = verification_repair::rerun_first(db, &t)?;
            let pending = (0..commands.len()).filter(|i| !carried.iter().any(|(slot, _)| slot == i));
            let mut order: Vec<usize> = pending.clone()
                .filter(|i| first.contains(&json!(commands[*i])))
                .collect();
            let prioritized = order.len();
            order.extend(pending.filter(|i| !first.contains(&json!(commands[*i]))));
            retained["order"] = json!(order);
            let Some(prefix) = interrupted_prefix(db, &t, &retained, &order)? else {
                // Keep the original open intent and receipts. The existing recovery
                // barrier prevents retries on unconfirmed effects without owner action.
                let reason = "native_verification_outcome_unknown";
                let (interrupted_run, checkpoint) =
                    completion::interrupted_verification_runs(db, &t)?
                        .into_iter()
                        .next()
                        .map(|(run, intent)| {
                            let checkpoint = intent
                                .get("prefix")
                                .filter(|value| value.is_array())
                                .cloned()
                                .unwrap_or_else(|| json!([]));
                            (run, checkpoint)
                        })
                        .unwrap_or_default();
                lifecycle::event_tx(
                    db,
                    &t,
                    "NATIVE_RECOVERY_REQUIRED",
                    // Keep the durable checkpoint visible with the recovery
                    // barrier.  It is deliberately informational: an
                    // unfinished command is never promoted into the prefix and
                    // is never replayed after an upgrade/restart.
                    json!({
                        "reason":reason,
                        "replayed":false,
                        "run": interrupted_run,
                        "checkpoint": checkpoint,
                    }),
                )?;
                domain::native_recovery_required_tx(db, &t, reason)?;
                return Ok(None);
            };
            completion::settle_interrupted_verification_tx(db, &t)?;
            if prefix.is_empty() && authority.1.is_none() {
                if let Some(diagnosis) = verification_repair::diagnosis_recheck(
                    db,
                    &t,
                    &retained["commands"],
                    intent_digest.as_deref(),
                )? {
                    if diagnosis["changed_input"].is_null() {
                        if !domain::return_to_coordinator_for_tx(
                            db,
                            &t,
                            "verification_failed",
                            None,
                            json!({"verification_diagnosis":diagnosis}),
                        )? {
                            domain::stop_tx(db, &t, "verification_failed")?;
                        }
                        return Ok(None);
                    }
                    retained["diagnosis_recheck"] = diagnosis;
                }
            }
            retained["prefix"] = json!(prefix);
            lifecycle::request_tx(
                db,
                &t,
                "native-verifier",
                &run,
                "native_verification_intent",
                &retained,
                || Ok(retained.clone()),
            )?;
            let intent = VerificationIntent {
                run,
                revision,
                checkout_digest: intent_digest,
                isolated_inputs,
                plan: p,
                authority,
                checkout: intent_checkout,
            };
            intent.check(db, &t, &o)?;
            Ok(Some((
                commands,
                bound,
                std::sync::Arc::new(intent),
                order,
                prioritized,
                prefix,
                carried,
                carried_failure,
            )))
        })?)
        .await;
        let intent = match intent {
            Err(error) if error.code() == "verification_checkout_busy" => {
                return Ok(Verified::CheckoutBlocked);
            }
            result => result?,
        };
        let Some((commands, bound, intent, order, prioritized, mut keys, carried, carried_failure)) = intent else {
            return Ok(Verified::Recorded);
        };
        let run = intent.run.clone();
        let merge_witness = self
            .verification_merge_witness(task, owner, revision)
            .await?
            .filter(|w| w["digest"].as_str() == digest.as_deref() && digest.is_some());
        let t = task.to_owned();
        let peer_candidate = recv(self.executor.read(move |db| {
            Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM tasks src JOIN tasks peer ON peer.project_root=src.project_root AND peer.id!=src.id JOIN runtime_tasks r ON r.task_id=peer.id LEFT JOIN task_workspaces sw ON sw.task_id=src.id LEFT JOIN task_workspaces pw ON pw.task_id=peer.id WHERE src.id=?1 AND coalesce(sw.workspace_root,src.project_root)=coalesce(pw.workspace_root,peer.project_root) AND r.state IN ('PLANNING','EXECUTING','REVIEWING','VERIFYING','RECONCILING')) OR EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_HANDOFF_RECEIVED')", [&t], |r| r.get::<_, bool>(0))?)
        })?).await?;
        let mut final_snapshot = e.clone();
        let mut observed_failure = carried_failure;
        let mut failures: Vec<(Vec<String>, Value)> = Vec::new();
        let mut all_exits_observed = true;
        for (position, index) in order.iter().copied().enumerate().skip(keys.len()) {
            let argv = commands[index].clone();
            let before = final_snapshot.clone();
            // A separate, complete whole-checkout observation is needed for any
            // cross-task inference; the review binding may cover only task files.
            let before_peer = if peer_candidate && intent.isolated_inputs.is_none() {
                peer_witness(&root).await
            } else {
                None
            };
            let mode = if crate::native_cargo::selection(&argv).is_some()
                && !e.incomplete
                && !e.metadata_only
                && !e.cap_reached
            {
                CargoMode::Observe
            } else {
                CargoMode::Ordinary
            };
            let key = format!("{run}:{index}");
            let (mut receipt, mut environment, mut stale) = self
                .verification_run(
                    task, owner, &intent, index, &key, &argv, &bound, &digest, mode, false,
                )
                .await?;
            let mut key = key;
            let mut receipts = vec![receipt["tool_call_ref"].clone()];
            let first_environment =
                deterministic_write_denial(&receipt, environment, digest.as_deref());
            // The first environmental outcome of a fresh verification is rerun once,
            // exactly, by the runtime; a due recheck of a waiting verification is
            // itself that rerun.
            if let (Some(reason), false) = (
                environment.filter(|reason| *reason != "verification_snapshot_unavailable"),
                rechecking || stale.is_some() || observed_failure,
            ) {
                let (t, o, a, first) = (
                    task.to_owned(),
                    owner.clone(),
                    json!(argv),
                    receipt["tool_call_ref"].clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    completion::record_verification_rerun_tx(db, &t, &a, reason, &first)
                })?)
                .await?;
                key = format!("{run}:{index}:rerun");
                (receipt, environment, stale) = self
                    .verification_run(
                        task, owner, &intent, index, &key, &argv, &bound, &digest, mode, false,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
            }
            // Resource recovery is bounded to one exclusive retry of this command.
            if let (Some(class), None, None, false, 1) = (
                verification_repair::rerun_class(&receipt["observation"]),
                environment,
                stale.as_ref(),
                observed_failure,
                receipts.len(),
            ) {
                let reason = verification_repair::infrastructure_failure(&receipt["observation"])
                    .unwrap_or(class);
                let (t, o, a, first) = (
                    task.to_owned(),
                    owner.clone(),
                    json!(argv),
                    receipt["tool_call_ref"].clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    verification_repair::record_rerun_tx(db, &t, &a, class, reason, &first)
                })?)
                .await?;
                key = format!("{run}:{index}:rerun");
                (receipt, environment, stale) = self
                    .verification_run(
                        task, owner, &intent, index, &key, &argv, &bound, &digest, mode, true,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
            }
            if let Some(first_build) = stale {
                let current = self.execution_checkout(task, owner).await?;
                intent.check_checkout(&current, owner.epoch)?;
                if native_effects::observe_digest(root.clone())
                    .await
                    .ok()
                    .as_ref()
                    != digest.as_ref()
                {
                    let (t, o, r, last) = (task.to_owned(), owner.clone(), run.clone(), key);
                    let checking = intent.clone();
                    recv(self.executor.write(move |db| {
                        checking.check(db, &t, &o)?;
                        lifecycle::request_tx(db, &t, "native-verifier-finish", &r, "native_verification_finished",
                            &json!({"last_output":last}), || Ok(json!({
                                "settled":true,"last_output":last,"reason":"source_changed_before_cargo_rebuild"
                            })))?;
                        Ok(())
                    })?).await?;
                    // Let the next normal preflight read the active review binding.
                    return Ok(Verified::Waiting(std::time::Duration::from_millis(200)));
                }
                let (t, o, first, r) = (
                    task.to_owned(),
                    owner.clone(),
                    receipt["tool_call_ref"].clone(),
                    run.clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    let active = checking.revision;
                    lifecycle::event_tx(db, &t, "NATIVE_CARGO_ARTIFACT_REBUILD",
                        json!({"stale_ref":first,"built_ref":first_build,"run":r,"revision":active}))?;
                    Ok(())
                })?).await?;
                key = format!("{run}:{index}:cargo-rebuild");
                (receipt, environment, _) = self
                    .verification_run(
                        task,
                        owner,
                        &intent,
                        index,
                        &key,
                        &argv,
                        &bound,
                        &digest,
                        CargoMode::Rebuild,
                        false,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
            }
            // Drift is a change of what the review bound: with a task-file binding,
            // another actor's edit elsewhere in the checkout is not drift.
            let current = self.execution_checkout(task, owner).await?;
            intent.check_checkout(&current, owner.epoch)?;
            let mut fresh = native_effects::observe(root.clone()).await?;
            fresh.checkout_evidence = current.evidence(owner.epoch);
            crate::native_change_set::bind_task_files(&self.executor, &root, task, &mut fresh)
                .await?;
            let after_peer = if before_peer.is_some() {
                peer_witness(&root).await
            } else {
                None
            };
            let t = task.to_owned();
            let o = owner.clone();
            let checking = intent.clone();
            let expected = bound.clone();
            let (fresh, matches_binding) = recv(self.executor.read(move |db| {
                checking.check(db, &t, &o)?;
                let matches =
                    completion::verification_observation_matches(db, &t, &fresh, &expected)?;
                Ok((std::sync::Arc::new(fresh), matches))
            })?)
            .await?;
            final_snapshot = fresh.clone();
            all_exits_observed &= receipt["observation"]["complete"] == true
                && receipt["observation"]["exit_code"].is_i64();
            if !matches_binding {
                // The bound bytes changed while the command ran. Its result does not
                // verify the new bytes (an unobserved exit is never a pass). Settle the
                // run before invalidating its binding.
                let outcome = if all_exits_observed {
                    "observed"
                } else {
                    "unknown"
                };
                let (t, o) = (task.to_owned(), owner.clone());
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":key}),||Ok(json!({"settled":true,"reason":"verification_review_revision_changed","last_output":key,
                            "outcome":outcome,"settled_by":"runtime_reverify"})))?;
                    completion::review_changed_checkout_tx(db,&t,&fresh)
                })?).await?;
                return Ok(Verified::Recorded);
            }
            if receipt["observation"]["failure"] == "verification_review_revision_changed" {
                // Admission already refused an exact mismatching observation.
                // If the bytes were restored meanwhile, reobserve under a fresh
                // intent instead of recording a check for an unstarted process.
                let (t, o, run, output) = (task.to_owned(), owner.clone(), run.clone(), key);
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":output}),||Ok(json!({
                            "settled":true,"reason":"verification_input_restored","last_output":output
                        })))?;
                    Ok(())
                })?).await?;
                return Ok(Verified::Replanned);
            }
            let checkout_unchanged = !fresh.incomplete
                && !fresh.metadata_only
                && !fresh.cap_reached
                && fresh.project_digest.as_ref() == digest.as_ref();
            let stable_identity = checkout_unchanged
                .then(|| deterministic_write_denial(&receipt, environment, digest.as_deref()))
                .flatten();
            let repeated_in_run = stable_identity.is_some()
                && stable_identity == first_environment
                && receipts.len() == 2
                && receipts[0].is_string()
                && receipts[1].is_string()
                && receipts[0] != receipts[1];
            if let Some(reason) = environment {
                if observed_failure {
                    let (t, o) = (task.to_owned(), owner.clone());
                    let checking = intent.clone();
                    let blocker = json!({"argv":argv,"reason":reason,"receipts":receipts});
                    let mut settled = keys.clone();
                    settled.extend(carried.iter().cloned());
                    let keys = canonical_keys(&settled);
                    recv(self.executor.write(move |db| {
                        checking.check(db, &t, &o)?;
                        completion::record_verification_failure_before_environment_tx(
                            db, &t, &keys, &fresh, &blocker,
                        )?;
                        let finish = json!({"settled":true,"reason":"verification_failed",
                            "environment_blocker":blocker,"last_output":key});
                        lifecycle::request_tx(
                            db,
                            &t,
                            "native-verifier-finish",
                            &run,
                            "native_verification_finished",
                            &finish,
                            || Ok(finish.clone()),
                        )?;
                        Ok(())
                    })?)
                    .await?;
                    return Ok(Verified::Recorded);
                }
                let (t, o, a) = (task.to_owned(), owner.clone(), json!(argv));
                let remaining_commands: Vec<Vec<String>> = order[position + 1..]
                    .iter()
                    .map(|i| commands[*i].clone())
                    .collect();
                let checking = intent.clone();
                let wait = recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":key}),||Ok(json!({"settled":true,"reason":"verifier_environment","environment":reason,"last_output":key})))?;
                    let evidence = completion::VerificationRetryEvidence {
                        deterministic: stable_identity.as_deref().map(|identity| completion::DeterministicVerificationFailure {
                            identity, repeated_in_run,
                        }),
                        remaining_commands: &remaining_commands,
                    };
                    completion::record_verification_wait_tx(db, &t, &a, reason, &json!(receipts), unix_now()?, evidence)
                })?)
                .await?;
                // A completed technical retry budget hands the exact check to
                // the task's coordinator before a decision can reach the owner.
                if wait["technical_consultation"] == true {
                    return Ok(Verified::Recorded);
                }
                let left = wait["retry_after_s"].as_u64().unwrap_or(60);
                return Ok(Verified::Waiting(std::time::Duration::from_secs(left)));
            }
            let t = task.to_owned();
            let o = owner.clone();
            let observation = &receipt["observation"];
            let failed_here = observation["complete"] == true
                && observation["output_truncated"] == false
                && observation["failure"].is_null()
                && observation["signal"].is_null()
                && observation["exit_code"]
                    .as_i64()
                    .is_some_and(|code| (1..126).contains(&code));
            observed_failure |= failed_here;
            if failed_here {
                failures.push((argv.clone(), observation.clone()));
            }
            keys.push((index, key.clone()));
            let witness = matching_peer_witness(before_peer, after_peer, &receipt);
            let checking = intent.clone();
            let checkpoint = serde_json::to_string(&keys)?;
            let checkpoint_run = run.clone();
            recv(self.executor.write(move |db| {
                checking.check(db, &t, &o)?;
                if let Some(witness) = witness {
                    lifecycle::request_tx(
                        db,
                        &t,
                        "native-verifier-witness",
                        &key,
                        "verification_witness",
                        &witness,
                        || Ok(witness.clone()),
                    )?;
                }
                let observed = CommandObservation {
                    complete: receipt["observation"]["complete"] == true,
                    exit_code: receipt["observation"]["exit_code"]
                        .as_i64()
                        .map(|v| v as i32),
                    receipt_ref: receipt["tool_call_ref"].as_str().unwrap().into(),
                };
                completion::retain_check_with_inputs_tx(
                    db,
                    &t,
                    &o,
                    &key,
                    &argv,
                    &observed,
                    &fresh,
                    Some(&before),
                )?;
                // Advance the intent's durable checkpoint only after the
                // command receipt has been retained.  A replacement driver
                // consumes this exact prefix; an admitted-but-unsettled
                // command therefore remains outside it and is never replayed.
                db.execute(
                    "UPDATE runtime_requests SET result_json=json_set(result_json,'$.prefix',json(?1))
                     WHERE task_id=?2 AND actor='native-verifier' AND operation='native_verification_intent'
                       AND request_key=?3",
                    (&checkpoint, &t, &checkpoint_run),
                )?;
                Ok(())
            })?)
            .await?;
            // A previously failed command that fails again after its repair ends the run:
            // the rest stays owed and the failure routes again with exact evidence.
            if failed_here && position < prioritized {
                break;
            }
        }
        // Named test failures skip base comparison. Other eligible commands
        // retain one observation against the recorded base.
        for (argv, observation) in &failures {
            self.check_verifier_base(task, owner, &intent, &checkout, revision, argv, observation)
                .await?;
        }
        if intent.isolated_inputs.is_some() {
            let current = self.execution_checkout(task, owner).await?;
            intent.check_checkout(&current, owner.epoch)?;
            let mut fresh = native_effects::observe(root.clone()).await?;
            fresh.checkout_evidence = current.evidence(owner.epoch);
            crate::native_change_set::bind_task_files(&self.executor, &root, task, &mut fresh)
                .await?;
            final_snapshot = std::sync::Arc::new(fresh);
        }
        keys.extend(carried);
        let ordered_checks = keys;
        let keys = canonical_keys(&ordered_checks);
        let t = task.to_owned();
        let o = owner.clone();
        let checkout_id = checkout.worktree.as_ref().map(|w| w.id.clone());
        let verified = recv(self.executor.publication(move |store| {
            store.write(|db| {
                intent.check(db, &t, &o)?;
                if let Some(inputs) = &intent.isolated_inputs {
                    let same_review = completion::verification_observation_matches(
                        db, &t, &final_snapshot, &intent.authority.2)?;
                    let changed: std::collections::BTreeSet<_> = inputs.iter().filter(|(path, state)|
                        final_snapshot.task_files.get(*path) != Some(*state)
                            || !final_snapshot.verification_files.contains_key(*path))
                        .map(|(path, _)| path.clone()).collect();
                    if !same_review || !changed.is_empty() {
                        let invalidated: Vec<_> = ordered_checks.iter().filter(|(index, _)| {
                            !same_review || scheduler::policy::scoped_verification_file(&commands[*index])
                                .is_some_and(|path| changed.contains(path))
                        }).collect();
                        lifecycle::request_tx(db, &t, "native-verifier-finish", &run,
                            "native_verification_finished", &json!({"keys":keys}), || Ok(json!({
                                "settled":true,"reason":"isolated_verification_input_changed","keys":keys,
                                "changed_inputs":changed,"invalidated":invalidated,
                                "settled_checks":ordered_checks,"review_unchanged":same_review,
                            })))?;
                        if !same_review {
                            completion::review_changed_checkout_tx(db, &t, &final_snapshot)?;
                        }
                        return Ok(false);
                    }
                }
                let ready = require_producer_outputs_tx(store, db, &t, false)?;
                if ready {
                    let passed =
                        completion::record_verification_tx(db, &t, &keys, &final_snapshot)?;
                    if passed && !keys.is_empty() {
                        if let Some(witness) = &merge_witness {
                            crate::native_controls::record_verified_merge_tx(db, &t, witness)?;
                        }
                        let checkouts = match &checkout_id {
                            Some(id) => vec![id.clone()],
                            None => cortex_core::workspace::worktrees::assignments::integrated_checkout_ids(db, &t)?,
                        };
                        let elapsed_ms = u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX)
                            .max(1);
                        for id in checkouts {
                            lifecycle::event_tx(
                                db,
                                &t,
                                "NATIVE_WORKTREE_VERIFICATION_TIME",
                                json!({"checkout_id":id, "run":run, "elapsed_ms":elapsed_ms,
                                    "canonical_checkout":checkout_id.is_none()}),
                            )?;
                        }
                    }
                }
                lifecycle::request_tx(
                    db,
                    &t,
                    "native-verifier-finish",
                    &run,
                    "native_verification_finished",
                    &json!({"keys":keys}),
                    || Ok(json!({"settled":true})),
                )?;
                Ok(ready)
            })
        })?)
        .await?;
        Ok(if verified {
            Verified::Recorded
        } else {
            Verified::Replanned
        })
    }

    async fn record_verification_interruption(
        &self,
        task: &str,
        run: &str,
        index: usize,
    ) -> CoreResult<()> {
        let (task, run) = (task.to_owned(), run.to_owned());
        recv(self.executor.write(move |db| {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_VERIFICATION_INTERRUPTED",
                json!({"run":run,"index":index,"reason":SERVICE_STOPPED}),
            )?;
            Ok(())
        })?)
        .await
    }

    /// One run of one verification command under the run's intent: the receipt (its
    /// output retained under `key` as the runtime's own diagnostic) and whether its
    /// outcome was environmental (`completion::verifier_environment`), judged against
    /// the task's own worker runs of the same command on the same checkout.
    #[allow(clippy::too_many_arguments)]
    async fn verification_run(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        intent: &std::sync::Arc<VerificationIntent>,
        index: usize,
        key: &str,
        argv: &[String],
        bound: &str,
        digest: &Option<String>,
        mode: CargoMode,
        exclusive: bool,
    ) -> CoreResult<(Value, Option<&'static str>, Option<String>)> {
        let run = &intent.run;
        if let Err(stopped) = check_shutdown() {
            self.record_verification_interruption(task, run, index)
                .await?;
            return Err(stopped);
        }
        let mut receipt = match self
            .owner_verify_mode(
                task,
                owner,
                argv,
                mode,
                Some((intent.clone(), index)),
                None,
                exclusive,
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                json!({"tool_call_ref":key,"argv":argv,"profile":"native-readonly-landlock-seccomp",
                "observation":{"complete":false,"failure":err.code(),"exit_code":null}})
            }
        };
        if receipt["observation"]["failure"] == SERVICE_STOPPED {
            self.record_verification_interruption(task, run, index)
                .await?;
            return Err(CoreError::Refused(SERVICE_STOPPED));
        }
        // An immutable snapshot must match the complete preflight checkout
        // witness. The review may bind a narrower set of files.
        let container = argv.first().map(String::as_str) == Some("cortex-verify-container");
        if container
            && receipt["observation"]["complete"] == true
            && (digest
                .as_ref()
                .is_none_or(|d| receipt["source_evidence"]["source_digest"] != *d)
                || receipt["source_evidence"]["kind"] != "immutable_snapshot"
                || receipt["rerun_checkout_digest"] != json!(digest)
                || receipt["shared_verification"]["cleanup_confirmed"] != true
                || receipt["observation"]["output_truncated"] != false)
        {
            receipt["observation"]["complete"] = json!(false);
            receipt["observation"]["failure"] = json!("shared_verification_snapshot_mismatch");
        }
        // The owner verifier observes the bytes again immediately after the
        // selected command. An absent or changed source witness cannot bind Cargo.
        if digest
            .as_ref()
            .is_none_or(|d| receipt["cargo_artifact"]["observed_checkout_digest"] != *d)
            || receipt["observation"]["complete"] != true
        {
            receipt.as_object_mut().unwrap().remove("cargo_artifact");
        }
        if mode == CargoMode::Rebuild
            && receipt["observation"]["exit_code"] == 0
            && !receipt["cargo_artifact"].is_object()
        {
            receipt["observation"]["complete"] = json!(false);
            receipt["observation"]["failure"] = json!("cargo_artifact_unobservable");
        }
        if mode != CargoMode::Ordinary {
            receipt["cargo_artifact_status"] = json!(if !receipt["cargo_artifact"].is_object() {
                "unknown"
            } else if receipt["cargo_artifact"]["fresh"] == false {
                "built"
            } else {
                "reused"
            });
        }
        // The review binding identifies the work being checked. For live commands,
        // checkout digests are observations and do not identify runtime inputs.
        receipt["revision_digest"] = json!(bound);
        receipt["observed_checkout_digest"] = json!(digest);
        if intent.isolated_inputs.is_some() {
            if receipt["observation"]["complete"] == true
                && (receipt["source_evidence"]["kind"] != "isolated_file_copy"
                    || receipt["source_evidence"]["cleanup_confirmed"] != true
                    || receipt["observation"]["output_truncated"] != false)
            {
                receipt["observation"]["complete"] = json!(false);
                receipt["observation"]["failure"] = json!("verification_snapshot_unavailable");
            }
        } else if !container {
            if !receipt["initial_live_verification"].is_object() {
                receipt["source_evidence"]["kind"] = json!("live_checkout");
            }
            receipt["source_evidence"]["preflight_checkout_digest"] = json!(digest);
        }
        receipt["owner_epoch"] = json!(owner.epoch);
        receipt["run"] = json!(run);
        let t = task.to_owned();
        let mut raw = receipt.clone();
        let run_key = run.to_owned();
        let output_key = key.to_owned();
        let digests = [bound.to_owned(), digest.clone().unwrap_or_default()];
        let argv = argv.to_vec();
        let (environment, stale, raw) = recv(self.executor.write(move|db|{
            // A command already dispatched under this intent is an observed
            // effect even if later state/epoch/project changes disqualify it.
            let revision: Option<i64>=db.query_row("SELECT json_extract(result_json,'$.revision') FROM runtime_requests WHERE task_id=? AND actor='native-verifier' AND request_key=? AND operation='native_verification_intent'",(&t,&run_key),|r|r.get(0)).optional()?;
            if revision.is_none() {return Err(CoreError::Refused("verification_intent_missing"));}
            if raw["revision"].as_i64() != revision && mode != CargoMode::Ordinary {
                raw.as_object_mut().unwrap().remove("cargo_artifact");
                raw["cargo_artifact_status"] = json!("unknown");
                raw["observation"]["complete"] = json!(false);
                raw["observation"]["failure"] = json!("verification_intent_missing");
            }
            let mut stale = None;
            if mode == CargoMode::Observe && raw["cargo_artifact"]["fresh"] == true {
                let prior = prior_cargo_build(db, &t, &raw)?;
                if let Some((reference, build)) = prior {
                    if crate::native_cargo::stale(&raw["cargo_artifact"], &build) {
                        stale = Some(reference.clone());
                    }
                    raw["cargo_artifact_prior_ref"] = json!(reference);
                    raw["cargo_artifact"]["build_observed_checkout_digest"] = build["observed_checkout_digest"].clone();
                } else {
                    raw["cargo_artifact_status"] = json!("unknown");
                }
                // The current source is observed at reuse; only the older
                // compiler receipt can identify what the artifact was built from.
                raw["cargo_artifact"].as_object_mut().unwrap().remove("observed_checkout_digest");
            }
            if let Some(first_build) = &stale {
                raw["cargo_artifact_status"] = json!("stale");
                raw["cargo_artifact_prior_ref"] = json!(first_build);
                raw["cargo_artifact_observed_exit"] = raw["observation"]["exit_code"].clone();
                raw["observation"]["complete"] = json!(false);
                raw["observation"]["failure"] = json!("cargo_artifact_stale");
            }
            let observation=&raw["observation"];
            let failed=observation["complete"]==true && observation["exit_code"].as_i64().is_some_and(|c|c!=0);
            let worker_passed=mode != CargoMode::Rebuild && failed && completion::worker_passed_tx(db,&t,&argv,&[digests[0].as_str(),digests[1].as_str()],&raw)?;
            let environment = if observation["failure"] == "verification_review_revision_changed" {
                None
            } else {
                completion::verifier_environment(observation, worker_passed)
            };
            if matches!(
                environment,
                Some("verification_output_write_denied" | "verification_setup_permission_denied")
            ) {
                let diagnostic = match environment {
                    Some("verification_output_write_denied") => {
                        completion::verifier_output_write_diagnostic(observation)
                    }
                    Some("verification_setup_permission_denied") => {
                        completion::verifier_setup_permission_diagnostic(observation)
                    }
                    _ => None,
                }
                .map(|line| {
                    crate::machine::redact_display_text(&line.chars().take(1000).collect::<String>())
                });
                raw["verifier_environment"] = json!({"reason":environment,"diagnostic":diagnostic});
            }
            lifecycle::request_tx(db,&t,"native-verifier-output",&output_key,"native_command_output",&raw,||Ok(raw.clone()))?;
            Ok((environment, stale, raw))
        })?).await?;
        Ok((raw, environment, stale))
    }
}

fn same_scoped_authority(expected: &Value, candidate: &Value) -> bool {
    expected["scoped_copy"] == true
        && candidate["scoped_copy"] == true
        && [
            "revision",
            "binding_digest",
            "review_event",
            "owner_close_event",
            "owner_epoch",
            "checkout",
            "cwd",
            "plan_digest",
            "commands",
        ]
        .iter()
        .all(|key| expected.get(*key) == candidate.get(*key))
}

/// A settled input change can carry observed results from unaffected slots under the
/// same authority. Rejoin each key to its original start, output and check.
fn carried_isolated_checks(
    db: &rusqlite::Connection,
    task: &str,
    current: &Value,
) -> CoreResult<Vec<(usize, String)>> {
    use rusqlite::OptionalExtension;
    if current["scoped_copy"] != true {
        return Ok(Vec::new());
    }
    let previous: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT i.result_json, f.result_json FROM runtime_requests i
             LEFT JOIN runtime_requests f ON f.task_id=i.task_id AND f.request_key=i.request_key
               AND f.actor='native-verifier-finish' AND f.operation='native_verification_finished'
             WHERE i.task_id=? AND i.actor='native-verifier' AND i.operation='native_verification_intent'
             ORDER BY i.rowid DESC LIMIT 1",
            [task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((intent, finish)) = previous else {
        return Ok(Vec::new());
    };
    let intent: Value = serde_json::from_str(&intent)?;
    if !same_scoped_authority(current, &intent) {
        return Ok(Vec::new());
    }
    let mut invalidated = Vec::new();
    let candidates = if let Some(finish) = finish {
        let finish: Value = serde_json::from_str(&finish)?;
        if finish["settled"] != true
            || finish["reason"] != "isolated_verification_input_changed"
            || finish["review_unchanged"] != true
        {
            return Ok(Vec::new());
        }
        invalidated = serde_json::from_value(finish["invalidated"].clone())?;
        finish["settled_checks"].clone()
    } else {
        // An open intent's own commands are reconciled strictly by
        // interrupted_prefix. Only its separately inherited keys belong here.
        intent["carried"].clone()
    };
    if candidates.is_null() {
        return Ok(Vec::new());
    }
    let candidates: Vec<(usize, String)> = serde_json::from_value(candidates)?;
    let mut carried = std::collections::BTreeMap::new();
    for (index, key) in candidates {
        if invalidated.contains(&(index, key.clone())) {
            continue;
        }
        let Some((source, slot)) = key.split_once(':') else {
            continue;
        };
        if slot.split(':').next().and_then(|slot| slot.parse().ok()) != Some(index) {
            continue;
        }
        let original = verification_request(
            db, task, "native-verifier", "native_verification_intent", source,
        )?;
        if !same_scoped_authority(current, &original) {
            continue;
        }
        let Some(argv) = current["commands"].get(index) else {
            continue;
        };
        let args: Vec<String> = serde_json::from_value(argv.clone())?;
        let Some(path) = scheduler::policy::scoped_verification_file(&args) else {
            continue;
        };
        let input = &current["isolated_inputs"][path];
        if input.is_string()
            && *input == original["isolated_inputs"][path]
            && settled_prefix_check(db, task, &original, source, index, &key, None, true)?
        {
            if carried.insert(index, key).is_some() {
                return Err(CoreError::Refused("verification_receipt_ambiguous"));
            }
        }
    }
    Ok(carried.into_iter().collect())
}

/// Reuse original keys, not copied receipts. A new intent carries those keys
/// forward so a second interruption cannot cause the original prefix to run
/// again. The writer checkpoints the whole accumulated list after each receipt,
/// so a replacement's checkpoint legitimately holds earlier-run keys followed
/// by its own retained keys; only genuinely new starts become the suffix.
fn interrupted_prefix(
    db: &rusqlite::Connection,
    task: &str,
    current: &Value,
    order: &[usize],
) -> CoreResult<Option<Vec<(usize, String)>>> {
    let pending = completion::interrupted_verification_runs(db, task)?;
    let (run, previous) = match pending.as_slice() {
        [] => return Ok(Some(Vec::new())),
        [intent] => intent,
        _ => return Ok(None),
    };
    let starts = db.prepare(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=?1 AND type='NATIVE_COMMAND_STARTED'
         AND json_extract(payload_json,'$.verificationRun')=?2 ORDER BY id",
    )?.query_map((task, run), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?.collect::<Result<Vec<_>, _>>()?;
    let records = |actor, operation| -> CoreResult<i64> {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_requests WHERE task_id=?1 AND actor=?2 AND operation=?3
             AND substr(request_key,1,length(?4)+1)=?4||':'",
            (task, actor, operation, run),
            |row| row.get(0),
        )?)
    };
    // A start without both records may have had effects. A record without a start,
    // a retry or a non-contiguous sequence is not safe to treat as a prefix either.
    let count = starts.len() as i64;
    if records("native-verifier-output", "native_command_output")? != count
        || records("runtime-verifier", "verification_command")? != count
    {
        return Ok(None);
    }
    if starts.is_empty()
        && (previous["prefix"].as_array().is_some_and(Vec::is_empty)
            || (previous.get("prefix").is_none() && previous.get("plan_digest").is_none()))
    {
        // Even old intents can be replaced when no command was ever admitted.
        return Ok(Some(Vec::new()));
    }
    let same_inputs = |intent: &Value| {
        let scoped = same_scoped_authority(current, intent);
        current["digest"].is_string()
            && intent["digest"].is_string()
            && current
                .as_object()
                .unwrap()
                .iter()
                .all(|(key, value)| (scoped && key == "digest") || intent.get(key) == Some(value))
    };
    if !same_inputs(previous) {
        return Ok(None);
    }
    let Ok(mut prefix) = serde_json::from_value::<Vec<(usize, String)>>(previous["prefix"].clone())
    else {
        return Ok(None);
    };
    // Bound the durable checkpoint before `order` is indexed with it: its keys
    // are plan positions, so each entry occupies exactly one of them.
    if prefix.len() > order.len() {
        return Ok(None);
    }
    // This run's own keys can only be the checkpoint's trailing segment: the
    // writer appended them after the prefix it inherited from the earlier runs.
    let own = format!("{run}:");
    let retained_here = prefix
        .iter()
        .rev()
        .take_while(|(_, key)| key.starts_with(&own))
        .count();
    if retained_here
        != prefix
            .iter()
            .filter(|(_, key)| key.starts_with(&own))
            .count()
        || retained_here > starts.len()
        || prefix
            .len()
            .saturating_add(starts.len().saturating_sub(retained_here))
            > order.len()
    {
        return Ok(None);
    }
    let inherited = prefix.len() - retained_here;
    for (offset, (index, key)) in prefix.iter().enumerate() {
        if *index != order[offset] {
            return Ok(None);
        }
        let Some((source, slot)) = key.rsplit_once(':') else {
            return Ok(None);
        };
        let original = verification_request(
            db,
            task,
            "native-verifier",
            "native_verification_intent",
            source,
        )?;
        // An earlier run's key keeps its own successful, bound receipt.  This
        // run's own key must also match the exact start event that produced it,
        // consumed once and in order.
        let start = if offset >= inherited {
            let (event, raw) = &starts[offset - inherited];
            Some((*event, serde_json::from_str::<Value>(raw)?))
        } else {
            None
        };
        if slot != index.to_string()
            || !same_inputs(&original)
            || !settled_prefix_check(
                db,
                task,
                &original,
                source,
                *index,
                key,
                start.as_ref().map(|(event, start)| (*event, start)),
                false,
            )?
        {
            return Ok(None);
        }
    }
    // Only genuinely new, contiguous starts of this run are appended, in the
    // verification order, and only with a settled matching receipt.
    for (event, raw) in &starts[retained_here..] {
        let index = order[prefix.len()];
        let key = format!("{run}:{index}");
        let start = serde_json::from_str::<Value>(&raw)?;
        if !settled_prefix_check(
            db, task, previous, run, index, &key, Some((*event, &start)), false,
        )? {
            return Ok(None);
        }
        prefix.push((index, key));
    }
    Ok(Some(prefix))
}

fn verification_request(
    db: &rusqlite::Connection,
    task: &str,
    actor: &str,
    operation: &str,
    key: &str,
) -> CoreResult<Value> {
    let raw: Option<String> = db
        .query_row(
            "SELECT result_json FROM runtime_requests
         WHERE task_id=? AND actor=? AND operation=? AND request_key=?",
            (task, actor, operation, key),
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or(Value::Null))
}

fn settled_prefix_check(
    db: &rusqlite::Connection,
    task: &str,
    intent: &Value,
    run: &str,
    index: usize,
    key: &str,
    start: Option<(i64, &Value)>,
    allow_failure: bool,
) -> CoreResult<bool> {
    let output = verification_request(
        db,
        task,
        "native-verifier-output",
        "native_command_output",
        key,
    )?;
    let check = verification_request(db, task, "runtime-verifier", "verification_command", key)?;
    let Some(reference) = output["tool_call_ref"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    let argv = &intent["commands"][index];
    let digest = &intent["digest"];
    let rerun_source_matches = if intent["scoped_copy"] == true {
        serde_json::from_value::<Vec<String>>(argv.clone())
            .ok()
            .is_some_and(|args| {
                scheduler::policy::scoped_verification_file(&args).is_some_and(|path| {
                    let expected = &intent["isolated_inputs"][path];
                    expected.is_string()
                        && output["source_evidence"]["kind"] == "isolated_file_copy"
                        && output["source_evidence"]["inputs"] == json!({ (path):expected })
                        && output["source_evidence"]["cleanup_confirmed"] == true
                        && (check["exit_code"] != 0
                            || check["comparison_inputs"] == output["source_evidence"]["inputs"])
                })
            })
    } else {
        output["rerun_checkout_digest"] == *digest
    };
    let settled = |obs: &Value| {
        obs["complete"] == true
            && obs["exit_code"].as_i64().is_some_and(|code| {
                code == 0 || (allow_failure && (1..126).contains(&code))
            })
            && obs["failure"].is_null()
            && obs["signal"].is_null()
    };
    if output["run"] != run
        || check["receipt_ref"] != reference
        || [&output, &check].into_iter().any(|receipt| {
            receipt["argv"] != *argv
                || receipt["owner_epoch"] != intent["owner_epoch"]
                || receipt["revision"] != intent["revision"]
                || receipt["revision_digest"] != intent["binding_digest"]
                || receipt["checkout"] != intent["checkout"]["checkout"]
                || receipt["output_truncated"] == true
                || receipt["truncated"] == true
        })
        || check["review_event"] != intent["review_event"]
        || check["owner_close_event"] != intent["owner_close_event"]
        || output["cwd"] != intent["cwd"]
        || (intent["checkout"].is_object()
            && (check["cwd"] != intent["cwd"] || check["task"] != task || output["task"] != task))
        || output["source_evidence"] != check["source_evidence"]
        || output["observed_checkout_digest"] != *digest
        || !rerun_source_matches
        || output["cargo_artifact_status"] == "stale"
        || !settled(&check)
        || !settled(&output["observation"])
        || check["exit_code"] != output["observation"]["exit_code"]
        || output["observation"]["output_truncated"] != false
    {
        return Ok(false);
    }
    let events = |kind, field| -> CoreResult<Vec<(i64, Value)>> {
        let mut stmt = db.prepare(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
             AND type=? AND json_extract(payload_json,?)=? LIMIT 2",
        )?;
        let rows = stmt.query_map((task, kind, field, reference), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, raw) = row?;
            Ok((id, serde_json::from_str(&raw)?))
        })
        .collect()
    };
    let started = events("NATIVE_COMMAND_STARTED", "$.ref")?;
    let finished = events("NATIVE_COMMAND_FINISHED", "$.receipt.tool_call_ref")?;
    let ([(start_id, recorded)], [(finish_id, terminal)]) =
        (started.as_slice(), finished.as_slice())
    else {
        return Ok(false);
    };
    let terminal = &terminal["receipt"];
    if start.is_some_and(|(id, event)| id != *start_id || event != recorded)
        || start_id >= finish_id
        || recorded["verificationRun"] != run
        || recorded["verificationIndex"] != index
        || recorded["argv"] != *argv
        || recorded["revision"] != intent["revision"]
        || terminal["argv"] != *argv
        || terminal["owner_epoch"] != intent["owner_epoch"]
        || terminal["revision"] != intent["revision"]
        || terminal["observation"] != output["observation"]
        || (intent["scoped_copy"] == true
            && terminal["source_evidence"] != output["source_evidence"])
    {
        return Ok(false);
    }
    // A receipt already consumed by a verification result (or repeated under a
    // different output/check key) must be rejected before the suffix can start.
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.checks') c
             WHERE e.task_id=?1 AND e.type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED')
             AND json_extract(c.value,'$.receipt_ref')=?2)
         AND NOT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?1 AND request_key!=?3
             AND ((actor='runtime-verifier' AND operation='verification_command'
                 AND json_extract(result_json,'$.receipt_ref')=?2)
             OR (actor='native-verifier-output' AND operation='native_command_output'
                 AND json_extract(result_json,'$.tool_call_ref')=?2)))",
        (task, reference, key),
        |row| row.get(0),
    )?)
}

/// The retained check keys of a run in plan order, whatever order the commands ran in.
fn canonical_keys(keys: &[(usize, String)]) -> Vec<String> {
    let mut keys = keys.to_vec();
    keys.sort_by_key(|(index, _)| *index);
    keys.into_iter().map(|(_, key)| key).collect()
}

/// A witness is deliberately optional: detached HEAD, inaccessible Git, incomplete
/// observations and oversized manifests cannot support cross-task attribution.
type PeerWitness = (
    String,
    String,
    String,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    crate::native_change_set::Snapshot,
);
async fn peer_witness(root: &std::path::Path) -> Option<PeerWitness> {
    let branch = native_effects::git_with_limit(root, &["symbolic-ref", "--quiet", "HEAD"], 4096)
        .await
        .ok()?;
    let branch = std::str::from_utf8(&branch).ok()?.trim_end_matches('\n');
    if !branch.starts_with("refs/heads/") || branch.contains('\n') {
        return None;
    }
    let cwd = std::fs::canonicalize(root).ok()?.to_str()?.to_owned();
    let (snapshot, manifest, raw) = native_effects::observe_review_manifest(root.to_owned())
        .await
        .ok()?;
    let manifest = manifest?;
    if manifest.len() > 5_000
        || manifest
            .iter()
            .chain(raw.iter())
            .map(|(p, h)| p.len() + h.len())
            .sum::<usize>()
            > 1_000_000
    {
        return None;
    }
    let dirty = crate::native_change_set::snapshot(root.to_owned()).await;
    if dirty.as_ref().ok()?.len() > 5_000 {
        return None;
    }
    Some((
        branch.to_owned(),
        cwd,
        snapshot.project_digest?,
        manifest,
        raw,
        dirty,
    ))
}

fn matching_peer_witness(
    before: Option<PeerWitness>,
    after: Option<PeerWitness>,
    receipt: &Value,
) -> Option<Value> {
    let (branch, cwd, digest, manifest, files, dirty) = before?;
    let (end_branch, end_cwd, end_digest, end_manifest, end_files, end_dirty) = after?;
    if branch != end_branch
        || cwd != end_cwd
        || digest != end_digest
        || manifest != end_manifest
        || files != end_files
        || dirty != end_dirty
        || receipt["source_evidence"]["kind"] == "npm_source_snapshot"
        || receipt["observed_checkout_digest"] != digest
        || receipt["observation"]["complete"] != true
        || receipt["observation"]["output_truncated"] != false
    {
        return None;
    }
    Some(
        json!({"receipt_ref":receipt["tool_call_ref"],"branch":branch,"cwd":cwd,
        "checkout_digest":digest,"manifest":manifest,"files":files,"dirty_paths":dirty.ok()?.keys().collect::<Vec<_>>()}),
    )
}

fn prior_cargo_build(
    db: &rusqlite::Connection,
    task: &str,
    current: &Value,
) -> CoreResult<Option<(String, Value)>> {
    let mut query = db.prepare(
        "SELECT output.result_json FROM (
           SELECT rowid AS receipt_order,result_json FROM runtime_requests WHERE task_id=? AND actor='native-verifier-output'
           AND operation='native_command_output' ORDER BY rowid DESC LIMIT 64
         ) output JOIN runtime_requests intent
           ON intent.task_id=?1 AND intent.actor='native-verifier'
           AND intent.operation='native_verification_intent'
           AND intent.request_key=json_extract(output.result_json,'$.run')
           AND json_extract(intent.result_json,'$.revision')=json_extract(output.result_json,'$.revision')
           AND json_extract(intent.result_json,'$.digest')=json_extract(output.result_json,'$.cargo_artifact.observed_checkout_digest')
         WHERE json_extract(output.result_json,'$.cargo_artifact.fresh')=0
           AND json_extract(output.result_json,'$.cargo_artifact.private_target')=0
           AND json_extract(output.result_json,'$.cargo_artifact.binary_sha256')=?2
           AND json_extract(output.result_json,'$.owner_epoch')=?3 ORDER BY output.receipt_order DESC",
    )?;
    let mut found: Option<(String, Value)> = None;
    for raw in query.query_map(
        (
            task,
            current["cargo_artifact"]["binary_sha256"].as_str(),
            current["owner_epoch"].as_i64(),
        ),
        |row| row.get::<_, String>(0),
    )? {
        let earlier: Value = serde_json::from_str(&raw?)?;
        if earlier["argv"] == current["argv"]
            && earlier["cwd"] == current["cwd"]
            && earlier["checkout"] == current["checkout"]
            && earlier["tool_call_ref"].is_string()
            && crate::native_cargo::same_artifact(
                &current["cargo_artifact"],
                &earlier["cargo_artifact"],
            )
        {
            let artifact = &earlier["cargo_artifact"];
            if let Some((_, selected)) = &found {
                if selected["observed_checkout_digest"] != artifact["observed_checkout_digest"] {
                    return Ok(None);
                }
            } else {
                found = Some((
                    earlier["tool_call_ref"].as_str().unwrap().to_owned(),
                    artifact.clone(),
                ));
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod cargo_provenance_tests {
    use super::*;

    #[test]
    fn deterministic_write_denial_binds_complete_output_and_exact_inputs() {
        let reason = Some("verification_output_write_denied");
        let diagnostic = "error TS5033: Could not write file '/src/dist/index.js': EACCES.";
        let mut receipt = json!({
            "revision_digest":"reviewed-files",
            "observation":{"complete":true,"output_truncated":false,"stderr":diagnostic},
        });
        let key = deterministic_write_denial(&receipt, reason, Some("source")).unwrap();
        assert_eq!(
            deterministic_write_denial(&receipt, reason, Some("source")),
            Some(key.clone())
        );
        assert_ne!(
            deterministic_write_denial(&receipt, reason, Some("edited")),
            Some(key.clone())
        );
        assert!(deterministic_write_denial(&receipt, reason, None).is_none());
        receipt["observation"]["stderr"] =
            json!("error TS5033: Could not write file '/src/dist/other.js': EACCES.");
        assert_ne!(
            deterministic_write_denial(&receipt, reason, Some("source")),
            Some(key)
        );
        receipt["observation"]["output_truncated"] = json!(true);
        assert!(deterministic_write_denial(&receipt, reason, Some("source")).is_none());
    }

    #[tokio::test]
    async fn a_later_verifier_environment_block_keeps_the_observed_check_failure() {
        let project = std::env::temp_dir().join(format!(
            "cortex-verification-mixed-{}",
            native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&project).unwrap();
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _scratch = Scratch(project.clone());
        // Keep Git discovery inside this fixture even in project-local scratch.
        assert!(std::process::Command::new("/usr/bin/git")
            .current_dir(&project)
            .env_clear()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        std::fs::write(project.join("input"), "original\n").unwrap();
        let key = cortex_core::ProjectKey::new(&project, cortex_core::StoreChannel::Dev).unwrap();
        let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap();
        let owner = host
            .create(
                "mixed".into(),
                "Verify combined outcomes".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let digest = native_effects::observe(project.clone())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let failed = json!(["/bin/sh", "-c", "echo 'failing fixture assertion'; exit 1"]);
        let blocked = json!(["/bin/sh", "-c",
            "if echo unsafe >input; then exit 99; fi; printf '%s\\n' \"error TS5033: Could not write file 'input': EACCES: permission denied\"; exit 2"]);
        let suffix = json!(["/bin/sh", "-c", "exit 0"]);
        let commands = json!([failed, blocked, suffix]);
        let revision = recv(host.executor.write(move |db| {
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id='mixed'",
                [json!({"tasks":[],"verification":commands}).to_string()])?;
            let revision = domain::task_tx(db, "mixed")?.1;
            lifecycle::event_tx(db, "mixed", "REVIEW_NOT_REQUIRED",
                json!({"revision":revision,"revision_digest":digest}))?;
            Ok(revision)
        }).unwrap()).await.unwrap();
        assert!(matches!(
            host.verify_plan("mixed", &owner, revision).await.unwrap(),
            Verified::Recorded
        ));
        assert_eq!(
            std::fs::read_to_string(project.join("input")).unwrap(),
            "original\n"
        );
        recv(host.executor.read(move |db| {
            assert_eq!(domain::task_tx(db, "mixed")?.0, TaskState::Planning);
            let raw: String = db.query_row("SELECT payload_json FROM runtime_events
                WHERE task_id='mixed' AND type='VERIFICATION_FAILED'", [], |row| row.get(0))?;
            let event: Value = serde_json::from_str(&raw)?;
            assert_eq!(event["checks"].as_array().unwrap().len(), 1);
            assert_eq!(event["checks"][0]["argv"], failed);
            assert_eq!(event["checks"][0]["exit_code"], 1);
            assert_eq!(event["unresolved_commands"], json!([failed, blocked, suffix]));
            assert_eq!(event["environment_blocker"]["argv"], blocked);
            assert_eq!(event["environment_blocker"]["reason"], "verification_output_write_denied");
            assert_eq!(event["environment_blocker"]["receipts"].as_array().unwrap().len(), 1);
            let context = cortex_core::recovery_context::snapshot(db, "mixed")?;
            let recovery = &context["verification_failure"];
            assert_eq!(recovery["failed_commands"][0]["argv"], failed);
            assert_eq!(recovery["environment_blocker"]["reason"], "verification_output_write_denied");
            let records: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='mixed'
                AND type IN ('VERIFICATION_PASSED','VERIFICATION_ENVIRONMENT_WAIT','VERIFICATION_RERUN')", [], |row| row.get(0))?;
            assert_eq!(records, 0);
            Ok(())
        }).unwrap()).await.unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn host_verification_does_not_block_an_independent_assignment_or_start_twice() {
        use std::{os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};

        struct Scratch {
            root: PathBuf,
            checkout: Option<PathBuf>,
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                if let Some(checkout) = &self.checkout {
                    let _ = Command::new("/usr/bin/git")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .current_dir(self.root.join("project"))
                        .args(["worktree", "remove", "--force"])
                        .arg(checkout)
                        .output();
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let mut scratch = Scratch {
            root: std::env::temp_dir().join(format!(
                "cortex-verification-concurrency-{}",
                native_effects::identity().unwrap()
            )),
            checkout: None,
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&scratch.root)
            .unwrap();
        let project = scratch.root.join("project");
        let worktrees = scratch.root.join("worktrees");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&worktrees).unwrap();
        std::fs::write(project.join(".gitignore"), "/verification-release\n").unwrap();
        std::fs::write(project.join("verify-fixture"),
            "i=0; while [ ! -f verification-release ]; do i=$((i + 1)); [ \"$i\" -lt 240 ] || exit 7; /bin/sleep 0.05; done\n",
        ).unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", ".gitignore", "verify-fixture"][..],
            &["commit", "-qm", "Fixture"][..],
        ] {
            assert!(Command::new("/usr/bin/git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&project)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Cortex Test")
                .env("GIT_AUTHOR_EMAIL", "cortex@example.test")
                .env("GIT_COMMITTER_NAME", "Cortex Test")
                .env("GIT_COMMITTER_EMAIL", "cortex@example.test")
                .status()
                .unwrap()
                .success());
        }
        // A verifier can run this test in a Git checkout's own scratch.
        // Native worktree provisioning requires a machine root outside every
        // checkout. In nested scratch, open a real Git-linked project directly.
        let nested = !native_effects::no_checkout_marker(&scratch.root);
        let fixture = if nested {
            let linked = worktrees.join("fixture");
            assert!(Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&project)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    "-q",
                    "--detach"
                ])
                .arg(&linked)
                .status()
                .unwrap()
                .success());
            scratch.checkout = Some(linked.clone());
            linked
        } else {
            project.clone()
        };
        let key = cortex_core::ProjectKey::new(&fixture, cortex_core::StoreChannel::Dev).unwrap();
        let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap();
        let (task, owner) = if nested {
            let owner = host
                .create(
                    "verification-a".into(),
                    "Shared host verification A".into(),
                    "owner".into(),
                )
                .await
                .unwrap();
            ("verification-a".to_owned(), owner)
        } else {
            let started = host.executor.publication(move |store| {
                store.write(|db| {
                    db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                        [store.key().checkout_root().to_str().unwrap()])?;
                    Ok(())
                })?;
                let protocol = json!({"major":1,"minor":8});
                let draft = cortex_core::workspace::create_draft(store, "p", "owner", &json!({
                    "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.create",
                    "requestId":"create-a","target":"p","expectedVersion":"0","ownerEpoch":null,
                    "payload":{"description":"Shared host verification A","checkout":{"kind":"worktree"}}
                }))?.receipt;
                cortex_core::workspace::start_native_worktree(store, "p", "owner", &json!({
                    "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.start",
                    "requestId":"start-a","target":draft["target"],"expectedVersion":"1",
                    "ownerEpoch":null,"payload":{}
                }), &worktrees)
            }).unwrap().await.unwrap().unwrap();
            let task = started["task"].as_str().unwrap().to_owned();
            let owner = OwnerEpoch {
                owner: "owner".into(),
                epoch: started["owner"]["epoch"].as_i64().unwrap(),
            };
            (task, owner)
        };
        let other_owner = host
            .create(
                "independent-b".into(),
                "Run independent worker".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let checkout = host.execution_checkout(&task, &owner).await.unwrap();
        assert_ne!(checkout.path(), project);
        scratch.checkout = Some(checkout.path().to_owned());
        let release = checkout.path().join("verification-release");
        let digest = native_effects::observe(checkout.path().to_owned())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let task_id = task.clone();
        let evidence = checkout.evidence(owner.epoch);
        assert_eq!(evidence.is_some(), !nested);
        let command = json!(["/bin/sh", "verify-fixture"]);
        host.executor.write(move |db| {
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id=?",
                (json!({"tasks":[],"verification":[command]}).to_string(), &task_id))?;
            let revision = domain::task_tx(db, &task_id)?.1;
            // With a linked project the independent writer owns the primary checkout.
            if nested {
                db.execute("INSERT INTO task_workspaces VALUES ('independent-b',?,?)",
                    (project.to_str(),cortex_core::now()))?;
            }
            let mut reviewed = json!({"revision":revision,"revision_digest":digest});
            if let Some(binding) = evidence {
                reviewed["checkout"] = binding["checkout"].clone();
                reviewed["cwd"] = binding["cwd"].clone();
            }
            lifecycle::event_tx(db, &task_id, "REVIEW_NOT_REQUIRED", reviewed)?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',plan_json='{}' WHERE task_id='independent-b'", [])?;
            let revision = domain::task_tx(db, "independent-b")?.1;
            db.execute("INSERT INTO runtime_nodes VALUES ('independent-b',?,'independent','worker-backend-dev',
                'Make independent change','[]','[\"fixture.txt\"]','execution','pending',NULL,NULL)", [revision])?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        let spawned = std::sync::Arc::new(tokio::sync::Notify::new());
        let observer = spawned.clone();
        let checking = native_effects::PROCESS_SPAWN_OBSERVER.scope(
            Box::new(move |command| {
                if command.get_args().any(|arg| arg == "verify-fixture") {
                    observer.notify_one();
                }
            }),
            host.advance_step(task.clone(), owner.clone(), true),
        );
        let concurrent = async {
            // A hang guard, not a deadline under test: the verifier waits for the release
            // file, written only after this block, so a claim it blocked would wait forever.
            // It also covers the verifier's spawn and the store work of a loaded host.
            let other = tokio::time::timeout(std::time::Duration::from_secs(60), async {
                spawned.notified().await;
                let duplicate = host.advance_step(task.clone(), owner, true).await.unwrap();
                let claimed = host.advance_step("independent-b".into(), other_owner, true).await.unwrap();
                let copy = task.clone();
                let command_counts = host.executor.read(move |db| {
                    Ok(db.query_row("SELECT sum(type='NATIVE_COMMAND_STARTED'),sum(type='NATIVE_COMMAND_FINISHED')
                        FROM runtime_events WHERE task_id=?", [&copy], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?)
                }).unwrap().await.unwrap().unwrap();
                (duplicate, claimed, command_counts)
            }).await;
            std::fs::write(release, "").unwrap();
            other
        };
        let (verified, other) = tokio::join!(checking, concurrent);
        let (duplicate, claimed, counts) =
            other.expect("independent assignment blocked by the verifier");
        assert_eq!(duplicate["verificationRunning"], true, "{duplicate}");
        assert_eq!(
            claimed["assignments"][0]["node"], "independent",
            "{claimed}"
        );
        assert_eq!(
            counts,
            (1, 0),
            "the independent claim must precede the only verifier's exit"
        );
        assert_eq!(verified.unwrap()["recheck"], true);
        host.executor
            .read(move |db| {
                let pass: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events
                WHERE task_id=? AND type='VERIFICATION_PASSED'
                AND json_extract(payload_json,'$.checks[0].exit_code')=0)",
                    [&task],
                    |r| r.get(0),
                )?;
                assert!(pass, "the real verifier must finish successfully");
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }

    #[test]
    fn peer_witness_requires_matching_complete_receipt_and_checkout() {
        let files =
            std::collections::BTreeMap::from([("src/lib.rs".to_owned(), "hash".to_owned())]);
        let observed = Some((
            "refs/heads/main".to_owned(),
            "/project".to_owned(),
            "digest".to_owned(),
            files.clone(),
            files,
            Ok(Default::default()),
        ));
        let mut receipt = json!({"tool_call_ref":"r", "observed_checkout_digest":"digest", "observation":{
            "complete":true, "output_truncated":false, "exit_code":1}});
        let witness = matching_peer_witness(observed.clone(), observed.clone(), &receipt).unwrap();
        assert_eq!(witness["files"]["src/lib.rs"], "hash");
        let mut changed = observed.clone().unwrap();
        changed.0 = "refs/heads/other".into();
        assert!(matching_peer_witness(observed.clone(), Some(changed), &receipt).is_none());
        receipt["observation"]["output_truncated"] = json!(true);
        assert!(matching_peer_witness(observed.clone(), observed, &receipt).is_none());
    }

    #[test]
    fn cargo_reuse_requires_a_unique_source_bound_to_a_real_verification_intent() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_requests (
            task_id TEXT, actor TEXT, request_key TEXT, operation TEXT, result_json TEXT
        )",
        )
        .unwrap();
        let binary = "a".repeat(64);
        let old_source = "b".repeat(64);
        let new_source = "c".repeat(64);
        let mut old = json!({"argv":["cargo","test","--lib"],"cwd":"/fixture","owner_epoch":1,
        "run":"run1","revision":2,"tool_call_ref":"built","cargo_artifact":{
            "fresh":false,"private_target":false,"package":"fixture","target":null,
            "binary_sha256":binary,"binary_path":"debug/deps/fixture-cargo",
            "file_identity":"identity","observed_checkout_digest":old_source
        }});
        let mut current = old.clone();
        current["tool_call_ref"] = json!("current");
        current["cargo_artifact"]["fresh"] = json!(true);
        let insert = |actor: &str, key: &str, operation: &str, result: Value| {
            db.execute(
                "INSERT INTO runtime_requests VALUES('task',?,?,?,?)",
                (actor, key, operation, result.to_string()),
            )
            .unwrap();
        };
        insert(
            "native-verifier-output",
            "out1",
            "native_command_output",
            old.clone(),
        );
        assert!(prior_cargo_build(&db, "task", &current).unwrap().is_none());
        insert(
            "native-verifier",
            "run1",
            "native_verification_intent",
            json!({"revision":2,"digest":old_source}),
        );
        let prior = prior_cargo_build(&db, "task", &current).unwrap().unwrap();
        assert_eq!(prior.0, "built");
        assert!(!crate::native_cargo::stale(
            &current["cargo_artifact"],
            &prior.1
        ));
        current["cargo_artifact"]["observed_checkout_digest"] = json!(new_source);
        assert!(crate::native_cargo::stale(
            &current["cargo_artifact"],
            &prior.1
        ));
        old["run"] = json!("run2");
        old["tool_call_ref"] = json!("different_build");
        old["cargo_artifact"]["observed_checkout_digest"] = json!(new_source);
        insert(
            "native-verifier-output",
            "out2",
            "native_command_output",
            old,
        );
        insert(
            "native-verifier",
            "run2",
            "native_verification_intent",
            json!({"revision":2,"digest":new_source}),
        );
        assert!(prior_cargo_build(&db, "task", &current).unwrap().is_none());
    }
}

/// What one verification step left: an outcome recorded (passed, failed, or a
/// fresh review of changed bytes), or the runtime's own wait for the verifier's
/// environment with the time until its recheck.
pub(super) enum Verified {
    Recorded,
    Replanned,
    CheckoutBlocked,
    Waiting(std::time::Duration),
}

fn unix_now() -> CoreResult<f64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| CoreError::Refused("clock_unavailable"))?
        .as_secs_f64())
}

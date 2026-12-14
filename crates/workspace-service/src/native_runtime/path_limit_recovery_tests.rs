async fn fixture_coordinator_asks_at_path_limit(runtime: &Runtime) {
    use cortex_core::{channels::{self, Principal}, lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision}};
    let Ok(_active) = runtime.technical_consultations.try_lock() else {
        return;
    };
    runtime.host.executor.write(|db| {
        let task: String = db.query_row("SELECT task_id FROM runtime_tasks", [], |row| row.get(0))?;
        let Some(owed) = automatic::owed(db, &task)?.filter(|o| o.evidence["path_observation"].is_object()
            && o.evidence["strategy"] == automatic::TECHNICAL_CONSULTATION) else {
            return Ok(());
        };
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                    WHERE task_id=?1 AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'
                      AND json_extract(payload_json,'$.continuation_event')=?2", (&task, owed.event))?;
        let ConsultationAdmission::Run(admission) = automatic::admit_consultation_tx(db, &task, owed.event)? else {
            return Ok(());
        };
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(OwnerEpoch { owner:r.get(0)?, epoch:r.get(1)? }))?;
        let asked: i64 = db.query_row("SELECT count(*) FROM pending_questions", [], |r| r.get(0))?;
        let request = format!("stop:{}:{admission}", owed.event);
        let credential = channels::issue_tx(db, &task, &owner, Principal::TechnicalRecovery { request:&request, action:"retry" })?;
        channels::bind_session_tx(db, &credential, "fixture-path-coordinator")?;
        let identity = channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        channels::record_technical_recovery_tx(db, &identity, &credential.channel_id,
            &json!({"decision":"ask_owner","reason":"The retained path limit still prevents a complete observation.",
                "question":{"text":format!("May the path limit be re-checked? Confirmed driver stops: {}.", asked + 1),
                "description":"The retained path limit still prevents a complete observation.",
                "options":automatic::consultation_question_actions(db, &task, &request)?
                    .into_iter().map(|action| json!({"action":action,"label":if action == "retry_now" { "Retry now and re-check the path limit".to_owned() } else { format!("Choose {action}") }}))
                    .collect::<Vec<_>>()}}))?;
        channels::revoke_tx(db, &credential.channel_id)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&credential.channel_id])?;
        automatic::finish_consultation_tx(db, &task, owed.event, ConsultationDecision::AskOwner)
    }).unwrap().await.unwrap().unwrap();
}

/// The runtime's own pause after the consultation found nothing more to try (no owner
/// question): its report carries the factual driver-stop count.
async fn wait_for_path_limit_pause(runtime: &Runtime, phase: &str, ordinal: i64) -> Value {
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            fixture_coordinator_asks_at_path_limit(runtime).await;
            let report = runtime
                .host
                .executor
                .read(move |db| {
                    let (state, total, questions): (String, i64, i64) = db.query_row(
                        "SELECT state,(SELECT count(*) FROM runtime_events WHERE type='TASK_PAUSED_BY_RUNTIME'),
                            (SELECT count(*) FROM pending_questions) FROM runtime_tasks",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                    assert_eq!(questions, 0, "a process matter never opens an owner question");
                    if total != ordinal || state != "PAUSED" {
                        return Ok(None);
                    }
                    let (id, raw): (i64, String) = db.query_row(
                        "SELECT id,payload_json FROM runtime_events WHERE type='TASK_PAUSED_BY_RUNTIME' ORDER BY id DESC LIMIT 1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    let mut report: Value = serde_json::from_str(&raw)?;
                    report["id"] = json!(id);
                    Ok(Some(report))
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            if let Some(report) = report {
                let text = report["evidence"]["stop_text"].as_str().unwrap();
                assert!(
                    text.contains(&format!("Confirmed driver stops: {ordinal}."))
                        || text.contains(&format!("Подтверждённых остановок драйвера: {ordinal}.")),
                    "{text}"
                );
                return report;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await;
    match result {
        Ok(report) => report,
        Err(_) => panic!(
            "{phase} pause {ordinal}: phase={}, latest event={}",
            sql(runtime, "SELECT state FROM runtime_tasks").await,
            sql(
                runtime,
                "SELECT type FROM runtime_events ORDER BY id DESC LIMIT 1"
            )
            .await
        ),
    }
}

/// The owner's Resume of the runtime's pause re-checks the stopped phase once. The
/// fixture has no qualified route for the Workspace control, so the core Resume is
/// applied directly and the runtime follows the owed continuation.
async fn retry_path_limit(runtime: &Arc<Runtime>, _execution: &str, report: &Value) {
    let key = format!("resume-{}", report["id"]);
    runtime.host.executor.write(move |db| {
        let task: String = db.query_row("SELECT task_id FROM runtime_tasks", [], |r| r.get(0))?;
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(OwnerEpoch { owner: r.get(0)?, epoch: r.get(1)? }))?;
        let version = lifecycle::domain::pause_version_tx(db, &task)?;
        lifecycle::domain::owner_pause_tx(db, &task, &owner, &key, true, version)?;
        let owed = lifecycle::automatic::owed(db, &task)?.expect("pending path recheck");
        assert_eq!(owed.evidence["strategy"], "retry_unblocked");
        assert_eq!(owed.evidence["runtime_pause"], true);
        assert!(owed.evidence["path_observation"].is_object());
        assert!(owed.evidence["owner_choice"].is_null());
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    runtime.continue_owed_tasks().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_limit_owner_retry_rechecks_the_stopped_native_phase() {
    for phase in ["PLAN_READY", "VERIFYING", "RECONCILING", "ANSWER_READY"] {
        let (root, runtime, execution, task) = seeded(Routes {
            generation: AtomicUsize::new(0),
            default_available: false,
        })
        .await;
        std::fs::write(root.join("input.txt"), "available input").unwrap();
        let limit = crate::native_effects::PlainWalkLimit::set(&root, 0);
        let id = task.clone();
        let owner = runtime.host.executor.write(move |db| {
            lifecycle::event_tx(db,&id,"AUTOMATIC_POLICY_BOUND",json!({"policy":lifecycle::automatic::POLICY}))?;
            let plan = json!({"tasks":[{"id":"write_map","role":"general","objective":"Update the map",
                "dependencies":[],"scope":["map.md"],"delivers":["map"],"competencies":[],
                "base_sufficiency_reason":"The worker can update one local Markdown file."}],
                "outcomes":[{"id":"map","statement":"The map is updated"}],
                "verification":[["/usr/bin/test","-s","map.md"]]});
            lifecycle::plan::accept_tx(db,&id,"fixture-planner","map-plan",&plan)?;
            if phase != "PLAN_READY" {
                db.execute("UPDATE runtime_tasks SET state=? WHERE task_id=?", (phase,&id))?;
                db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id=?", [&id])?;
            }
            Ok(db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&id],
                |r| Ok(OwnerEpoch{owner:r.get(0)?,epoch:r.get(1)?}))?)
        }).unwrap().await.unwrap().unwrap();
        runtime.resume_task(task.clone(), owner).await.unwrap();
        let first = wait_for_path_limit_pause(&runtime, phase, 1).await;
        retry_path_limit(&runtime, &execution, &first).await;
        let second = wait_for_path_limit_pause(&runtime, phase, 2).await;
        assert_ne!(first["id"], second["id"]);
        assert_eq!(sql(&runtime,"SELECT count(*) FROM runtime_events WHERE type='NATIVE_DRIVER_STOPPED' AND json_extract(payload_json,'$.reason')='project_unobservable_too_many_paths'").await,"2");
        assert_eq!(
            sql(
                &runtime,
                "SELECT count(*) FROM runtime_events WHERE type='ASSIGNMENT_CREATED'"
            )
            .await,
            "0"
        );
        assert_eq!(
            sql(
                &runtime,
                "SELECT count(*) FROM runtime_events WHERE type='PLAN_ACCEPTED'"
            )
            .await,
            "1"
        );
        assert_eq!(
            sql(
                &runtime,
                "SELECT count(*) FROM runtime_events WHERE type='EXECUTION_BASELINE'"
            )
            .await,
            "0"
        );
        assert_eq!(sql(&runtime,"SELECT json_extract(payload_json,'$.state') FROM runtime_events WHERE type='NATIVE_TASK_CONTINUED' ORDER BY id DESC LIMIT 1").await,phase);
        drop(limit);
        if phase == "PLAN_READY" {
            let expected = crate::native_effects::observe_digest(root.clone())
                .await
                .unwrap();
            retry_path_limit(&runtime, &execution, &second).await;
            tokio::time::timeout(Duration::from_secs(8), async {
                while sql(
                    &runtime,
                    "SELECT count(*) FROM runtime_events WHERE type='ASSIGNMENT_CREATED'",
                )
                .await
                    == "0"
                {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(sql(&runtime,"SELECT json_extract(a.payload_json,'$.node') FROM runtime_events a JOIN runtime_events b ON b.task_id=a.task_id AND b.type='EXECUTION_BASELINE' AND b.id<a.id AND json_extract(b.payload_json,'$.kind')='observed' AND json_extract(b.payload_json,'$.revision')=json_extract(a.payload_json,'$.revision') WHERE a.type='ASSIGNMENT_CREATED' ORDER BY a.id LIMIT 1").await,"write_map");
            assert_eq!(sql(&runtime,"SELECT json_extract(payload_json,'$.revision_digest') FROM runtime_events WHERE type='EXECUTION_BASELINE' ORDER BY id LIMIT 1").await,expected);
            assert_eq!(
                sql(&runtime, "SELECT revision FROM runtime_tasks").await,
                "1"
            );
        }
        close(root, runtime).await;
    }
}

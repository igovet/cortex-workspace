#[test]
fn android_checkout_recovery_keeps_confirmed_result_and_removal_across_restart() {
    android_checkout_recovery(false);
}

#[test]
fn android_checkout_recovery_keeps_owner_version_on_removal_conflict() {
    android_checkout_recovery(true);
}

fn android_checkout_recovery(owner_edit: bool) {
    use crate::lifecycle::waits;
    use crate::store::documents::{Publication, Publisher};

    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let key = store.key().clone();
    let root = key.checkout_root().to_owned();
    let removed = "android/Legacy.kt";
    let created = "android/Native.kt";
    let question = "fixture-existing-recovery-question";
    let response = "Try again in this task";
    fs::create_dir(root.join("android")).unwrap();
    fs::write(root.join(removed), "original Android source\n").unwrap();
    let modified: Vec<_> = (0..11)
        .map(|id| format!("android/module-{id}.rs"))
        .collect();
    for path in &modified {
        fs::write(root.join(path), "base module\n").unwrap();
    }
    git(&root, &["add", "--", "android"]);
    git(&root, &["commit", "-qm", "Android baseline"]);
    let head = checkout::rework_base(&root, None, true).unwrap();

    store.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET node_id='android_glue',scope_json='[\"android\"]'
             WHERE task_id='fixture' AND assignment_ref='a1'", [],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET node_id='emu_setup' WHERE task_id='fixture' AND assignment_ref='a2'", [],
        )?;
        db.execute("DELETE FROM runtime_nodes WHERE task_id='fixture' AND node_id='dependent'", [])?;
        for assignment in ["a1", "a2"] {
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":assignment,"revision":1,"ordinary_isolation":true}))?;
        }
        Ok(())
    }).unwrap();
    let implementation = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let emulator = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    fs::remove_file(implementation.path().join(removed)).unwrap();
    fs::write(
        implementation.path().join(created),
        "replacement Android source\n",
    )
    .unwrap();
    for path in &modified {
        fs::write(implementation.path().join(path), "new module\n").unwrap();
    }
    settle(&store, "a1");
    settle(&store, "a2");

    let publisher = Publisher::new(&store);
    let draft = publisher
        .create_draft("fixture", "owner", "implementation", "r1-report")
        .unwrap();
    publisher.write_draft(
        "fixture", "owner", &draft.draft_id,
        &format!("{}\n\n# Android implementation\n\nReplaced the legacy source and updated eleven modules.\n",
            draft.markdown.lines().next().unwrap()),
    ).unwrap();
    let report = publisher
        .publish(
            "fixture",
            "owner",
            &draft.draft_id,
            "publish-r1-report",
            Publication {
                title: "Native Android glue",
                summary: "Replace legacy Android glue and update the platform modules",
                author: "worker-backend-dev",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    let result = json!({"status":"completed","report_ref":report.report_id,"node":"android_glue"});
    let historical_stop = store.write(|db| {
        let outcomes = json!([
            {"id":"distinct_ids","statement":"Native and web Android packages keep separate IDs"},
            {"id":"native_apk_build","statement":"Build the native Android APK"},
            {"id":"host_tests","statement":"Run host tests"},
        ]);
        let old_plan = json!({
            "outcomes":outcomes,
            "tasks":[{"id":"android_glue","role":"worker-backend-dev","objective":"Build Android glue",
                      "scope":["android"],"dependencies":[],"delivers":["distinct_ids","native_apk_build"]}]
        });
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":1,"plan":old_plan}))?;
        db.execute(
            "UPDATE runtime_nodes SET result_json=? WHERE task_id='fixture' AND assignment_ref='a1'",
            [result.to_string()],
        )?;
        event_tx(db, "fixture", "WORKER_COMPLETED",
            json!({"assignment_ref":"a1","revision":1,"node":"android_glue","result":result}))?;
        db.execute(
            "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
             WHERE task_id='fixture' AND assignment_ref='a2'", [],
        )?;
        let old_stop = event_tx(db, "fixture", "NATIVE_DRIVER_STOPPED",
            json!({"reason":"assignment_worktree_unsupported_patch","revision":1}))?;
        event_tx(db, "fixture", "AUTOMATIC_CONTINUATION",
            json!({"reason":"assignment_worktree_unsupported_patch","revision":1,
                "strategy":"repair","events":[{"id":old_stop,"type":"NATIVE_DRIVER_STOPPED"}]}))?;
        let plan = json!({"outcomes":outcomes,"tasks":[{"id":"glue_port","role":"worker-backend-dev",
            "objective":"Complete the Android implementation","dependencies":[],"scope":["android"],
            "delivers":["distinct_ids","native_apk_build","host_tests"]}]});
        db.execute(
            "UPDATE runtime_tasks SET state='WAITING_USER',revision=2,plan_json=? WHERE task_id='fixture'",
            [plan.to_string()],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('fixture',2,'glue_port','worker-backend-dev',
             'Complete the Android implementation','[]','[\"android\"]','execution','pending',NULL,NULL)", [],
        )?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2,"plan":plan}))?;
        let stop = event_tx(db, "fixture", "NATIVE_DRIVER_STOPPED",
            json!({"reason":"assignment_worktree_unintegrated","revision":2}))?;
        event_tx(db, "fixture", "AUTOMATIC_CONTINUATION",
            json!({"reason":"assignment_worktree_unintegrated","revision":2,
                "strategy":"repair","events":[{"id":stop,"type":"NATIVE_DRIVER_STOPPED"}]}))?;
        db.execute(
            "INSERT INTO pending_questions (id,task_id,dedup_key,text,options_json,status,created_at)
             VALUES (?,'fixture','fixture-recovery','How should this work continue?',?,'open','now')",
            (question, json!(["Start a separate task", "Investigate the runtime", response]).to_string()),
        )?;
        event_tx(db, "fixture", "USER_QUESTION_REQUESTED", json!({
            "question_id":question,"revision":2,"coordinator":true,"resume_state":"PLANNING",
            "options":["Start a separate task","Investigate the runtime",response],
        }))
    }).unwrap();

    if owner_edit {
        fs::write(root.join(removed), "new owner content at removed path\n").unwrap();
    }
    drop(store);
    let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
    assert!(root.join(removed).exists());
    assert!(!root.join(created).exists());
    assert!(store.read(|db| unsettled(db, "fixture")).unwrap());
    assert_eq!(
        store
            .read(|db| db
                .query_row(
                    "SELECT status FROM pending_questions WHERE id=?",
                    [question],
                    |row| row.get::<_, String>(0),
                )
                .map_err(Into::into))
            .unwrap(),
        "open"
    );
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(
        !root.join(created).exists(),
        "no integration before an owner answer"
    );
    assert!(root.join(removed).exists());
    store.read(|db| {
        let latest: String = db.query_row(
            "SELECT json_extract(payload_json,'$.question_id') FROM runtime_events
             WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED' ORDER BY id DESC LIMIT 1",
            [], |row| row.get(0),
        )?;
        assert_eq!(latest, question);
        let open: i64 = db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id='fixture' AND status='open'",
            [], |row| row.get(0),
        )?;
        assert_eq!(open, 1, "an integration poll must preserve the open owner question");
        Ok(())
    }).unwrap();

    store
        .write(|db| {
            assert!(waits::answer_selected_tx(
                db,
                "fixture",
                question,
                response,
                "text",
                None,
                Some(2)
            )?);
            Ok(())
        })
        .unwrap();
    drop(store);
    let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
    store
        .write(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT state FROM runtime_tasks WHERE task_id='fixture'",
                    [],
                    |row| row.get::<_, String>(0)
                )?,
                "PLANNING"
            );
            crate::lifecycle::domain::state_tx(db, "fixture", crate::TaskState::PlanReady, None)?;
            Ok(())
        })
        .unwrap();

    let evidence = crate::lifecycle::completion::EvidenceSnapshot {
        head: Some(head.clone()),
        project_digest: Some(crate::digest(&fs::read(root.join(removed)).unwrap())),
        ..Default::default()
    };
    assert!(store
        .write(|db| {
            crate::lifecycle::completion::begin_checkout_recovery_tx(db, "fixture", &evidence)
        })
        .unwrap());
    let recovery = integrate_ready(&store, "fixture", &owner);
    if owner_edit {
        recovery.unwrap();
        // The owner's later edit at the removed path blocks the transfer: the runtime keeps
        // the copy separately and untouched itself, with no owner question.
        assert!(!store.read(|db| pending_disposition(db, "fixture")).unwrap());
        assert_eq!(
            fs::read_to_string(root.join(removed)).unwrap(),
            "new owner content at removed path\n"
        );
        assert!(!root.join(created).exists());
        assert!(!implementation.path().join(removed).exists());
        assert_eq!(
            fs::read_to_string(implementation.path().join(created)).unwrap(),
            "replacement Android source\n"
        );
        assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
        store.read(|db| {
            let reason: String = db.query_row(
                "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
                 WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_RETIRED'
                   AND json_extract(payload_json,'$.assignment_ref')='a1'",
                [], |row| row.get(0),
            )?;
            assert_eq!(reason, "runtime_retained_checkout");
            Ok(())
        }).unwrap();
    } else {
        recovery.unwrap();
        assert!(!root.join(removed).exists());
        assert_eq!(
            fs::read_to_string(root.join(created)).unwrap(),
            "replacement Android source\n"
        );
        for path in &modified {
            assert_eq!(fs::read_to_string(root.join(path)).unwrap(), "new module\n");
        }
        assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
    }
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    if !owner_edit {
        integrate_ready(&store, "fixture", &owner).unwrap();
    }
    store
        .read(|db| {
            let events: Vec<(i64, String, String)> = db
                .prepare(
                    "SELECT id,type,payload_json FROM runtime_events WHERE task_id='fixture'
             AND type IN ('ASSIGNMENT_WORKTREE_INTEGRATED','ASSIGNMENT_WORKTREE_RETIRED',
                          'ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT','USER_ANSWER_RECEIVED')
             ORDER BY id",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(
                events
                    .iter()
                    .filter(|(_, kind, _)| kind == "USER_ANSWER_RECEIVED")
                    .count(),
                1
            );
            assert!(events.iter().all(|(id, _, _)| *id > historical_stop));
            let applied = events
                .iter()
                .find(|(_, kind, _)| kind == "ASSIGNMENT_WORKTREE_INTEGRATED");
            if owner_edit {
                assert!(applied.is_none());
                let (_, _, payload) = events
                    .iter()
                    .find(|(_, kind, _)| kind == "ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT")
                    .unwrap();
                let conflict: serde_json::Value = serde_json::from_str(payload)?;
                assert_eq!(conflict["path"], removed);
                assert_eq!(
                    conflict["original"][1],
                    crate::digest(b"original Android source\n")
                );
                assert_eq!(
                    conflict["actual_target"][1],
                    crate::digest(b"new owner content at removed path\n")
                );
                assert!(conflict.get("proposed").unwrap().is_null());
            } else {
                let (_, _, payload) = applied.unwrap();
                let receipt: serde_json::Value = serde_json::from_str(payload)?;
                assert_eq!(receipt["assignment_ref"], "a1");
                assert_eq!(receipt["revision"], 1);
                assert_eq!(receipt["paths"].as_array().unwrap().len(), 13);
                assert_eq!(receipt["removed_paths"], json!([removed]));
                assert!(receipt["target_fingerprints"]
                    .get(removed)
                    .unwrap()
                    .is_null());
                assert_eq!(
                    events
                        .iter()
                        .filter(|(_, kind, _)| kind == "ASSIGNMENT_WORKTREE_INTEGRATED")
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|(_, kind, _)| kind == "ASSIGNMENT_WORKTREE_RETIRED")
                        .count(),
                    1
                );
            }
            let retained: String = db.query_row(
            "SELECT result_json FROM runtime_nodes WHERE task_id='fixture' AND assignment_ref='a1'",
            [], |row| row.get(0),
        )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&retained)?,
                result
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM reports WHERE task_id='fixture' AND id=?",
                    [&report.report_id],
                    |row| row.get::<_, i64>(0)
                )?,
                1
            );
            Publisher::new(&store).verify_immutable_report_on(
                db,
                "fixture",
                &report.report_id,
                &report.sha256,
            )?;
            let replacement: (String, Option<String>) = db.query_row(
                "SELECT status,result_json FROM runtime_nodes
                 WHERE task_id='fixture' AND revision=2 AND node_id='glue_port'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(replacement, ("pending".to_owned(), None));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("beta.txt")).unwrap(),
        "base beta\n"
    );
    assert_eq!(checkout::rework_base(&root, None, true).unwrap(), head);
    assert!(checkout::integration::clean_target_index(&root).unwrap());
    assert!(emulator.path().is_dir());
}
#[test]
fn same_revision_handoff_reuses_the_bound_copy_during_checkout_review() {
    same_revision_handoff(&["alpha.txt"], true);
}

#[test]
fn same_revision_handoff_rejects_scope_drift() {
    same_revision_handoff(&["beta.txt"], false);
}

fn same_revision_handoff(scope: &[&str], compatible: bool) {
    struct Host;
    impl crate::scheduler::SchedulingPolicy for Host {
        fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
            Ok(true)
        }

        fn supports_assignment_worktrees(&self) -> bool {
            true
        }
    }

    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    store
        .write(|db| {
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_CREATED",
                json!({
                    "revision":1,"node":"first","assignment_ref":"a1"
                }),
            )?;
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({
                    "revision":1,"node":"first","assignment_ref":"a1","ordinary_isolation":true
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let checkout = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(checkout.path().join("alpha.txt"), "interrupted work\n").unwrap();
    settle(&store, "a1");
    TaskMachine::new(&store)
        .create("holder", "Independent checkout review", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='holder'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('holder',1,'review','worker-code-reviewer','Review','[]','[]','review','running','review-live',NULL)", [])?;
        event_tx(db, "holder", "REVIEW_STARTED",
            json!({"assignment_ref":"review-live","binding":"checkout"}))?;
        db.execute("UPDATE delegation_provisioning SET channel_id='old-channel' WHERE idempotency_key='a1'", [])?;
        db.execute("INSERT INTO trusted_channels VALUES
            ('old-channel','hash','fixture','old-thread',NULL,'worker','a1','attempt-a1',NULL,NULL,1,'now',NULL,NULL)", [])?;
        db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL,
            role='worker-general',scope_json=? WHERE task_id='fixture' AND node_id='first'",
            [json!(scope).to_string()])?;
        event_tx(db, "fixture", "ASSIGNMENT_RETRIED", json!({
            "revision":1,"node":"first","previous_assignment":"a1","handoff":true,
            "failure_class":"other_role_work","obstacle_retry":false,"scope":scope
        }))?;
        assert!(pending_dependencies(db, "fixture", 1, "first")?);
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='old-channel'", [])?;
        assert_eq!(pending_dependencies(db, "fixture", 1, "first")?, !compatible);
        assert!(pending_dependencies(db, "fixture", 1, "dependent")?);
        Ok(())
    }).unwrap();
    let claims = crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &Host).unwrap();
    if compatible {
        assert_eq!(claims.len(), 1);
        assert_ne!(claims[0], "a1");
        store
            .read(|db| {
                assert_eq!(
                    root_on(db, "fixture", &claims[0])?.as_deref(),
                    Some(checkout.path())
                );
                Ok(())
            })
            .unwrap();
    } else {
        assert!(claims.is_empty());
    }
    assert_eq!(
        fs::read_to_string(checkout.path().join("alpha.txt")).unwrap(),
        "interrupted work\n"
    );
    assert_eq!(
        fs::read_to_string(store.key().checkout_root().join("alpha.txt")).unwrap(),
        "base alpha\n"
    );
}

#[test]
fn same_revision_retry_rebinds_only_a_confirmed_predecessor_checkout() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    store.write(|db| {
        event_tx(db, "fixture", "ASSIGNMENT_CREATED", json!({
            "revision":1,"node":"first","assignment_ref":"a1"
        }))?;
        Ok(())
    }).unwrap();
    let checkout = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(checkout.path().join("alpha.txt"), "interrupted work\n").unwrap();
    settle(&store, "a1");
    store.write(|db| {
        db.execute("UPDATE delegation_provisioning SET channel_id='old-channel' WHERE idempotency_key='a1'", [])?;
        db.execute("INSERT INTO trusted_channels VALUES
            ('old-channel','hash','fixture','old-thread',NULL,'worker','a1','attempt-a1',NULL,NULL,1,'now',NULL,NULL)", [])?;
        db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
            WHERE task_id='fixture' AND node_id='first'", [])?;
        event_tx(db, "fixture", "ASSIGNMENT_RETRIED", json!({
            "revision":1,"node":"first","previous_assignment":"a1","failure_class":"runtime_restart"
        }))?;
        assert!(pending_dependencies(db, "fixture", 1, "first")?);
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='old-channel'", [])?;
        let open = event_tx(db, "fixture", "NATIVE_COMMAND_STARTED", json!({
            "channel_id":"old-channel","ref":"pending-command"
        }))?;
        assert!(pending_dependencies(db, "fixture", 1, "first")?);
        event_tx(db, "fixture", "NATIVE_COMMAND_RECOVERED", json!({"ref":"pending-command","start_id":open}))?;
        assert!(!pending_dependencies(db, "fixture", 1, "first")?);
        assert!(pending_dependencies(db, "fixture", 1, "dependent")?);
        assert!(!pending_dependencies(db, "fixture", 1, "second")?);

        let file = checkout.path().join("alpha.txt");
        fs::remove_file(&file)?;
        std::os::unix::fs::symlink("beta.txt", &file)?;
        for _ in 0..2 {
            assert!(matches!(
                retry_checkout_checkpoint(db, "fixture", 1, "first")?,
                RetryCheckout::Blocked
            ));
        }
        assert_eq!(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
              AND type='ASSIGNMENT_WORKTREE_CHECKPOINT_BLOCKED'",
            [], |row| row.get::<_, i64>(0),
        )?, 1);
        fs::remove_file(&file)?;
        fs::write(&file, "interrupted work\n")?;

        // A vanished process (`worker_lost`) keeps its copy just as a restart does.
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.failure_class','worker_lost')
            WHERE task_id='fixture' AND type='ASSIGNMENT_RETRIED'", [])?;
        let RetryCheckout::Ready(predecessor, epoch, checkpoint) =
            retry_checkout_checkpoint(db, "fixture", 1, "first")? else {
            panic!("expected the observed checkout to be ready");
        };
        // The replacement's brief names the worker's own changes in the kept copy.
        let carried = crate::worker_checkpoint::continuation(db, "fixture", 1, "first")?
            .expect("the retained copy's changes are carried");
        assert_eq!(carried["resumes_assignment"], "a1");
        assert_eq!(carried["changes_in_your_copy"]["available"], true);
        assert_eq!(carried["changes_in_your_copy"]["summary"]["files"][0]["path"], "alpha.txt");
        db.execute("UPDATE runtime_nodes SET status='running',assignment_ref='successor'
            WHERE task_id='fixture' AND node_id='first'", [])?;
        rebind_checkpoint(db, "fixture", 1, "first", &predecessor, "successor", epoch, &checkpoint)?;
        assert_eq!(root_on(db, "fixture", "successor")?.as_deref(), Some(checkout.path()));
        // A service stop records each running worker's changes before the restart.
        assert_eq!(crate::worker_checkpoint::record_running_tx(db, "service_stop")?, 1);
        assert_eq!(crate::worker_checkpoint::record_running_tx(db, "service_stop")?, 1);
        assert_eq!(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='ASSIGNMENT_CHECKPOINT_RECORDED'
              AND json_extract(payload_json,'$.assignment_ref')='successor'
              AND json_extract(payload_json,'$.reason')='service_stop'
              AND json_extract(payload_json,'$.changes.summary.files[0].path')='alpha.txt'",
            [], |row| row.get::<_, i64>(0),
        )?, 1, "recorded once per assignment and reason");
        Ok(())
    }).unwrap();
    assert_eq!(
        fs::read_to_string(checkout.path().join("alpha.txt")).unwrap(),
        "interrupted work\n",
    );
    assert_eq!(
        fs::read_to_string(store.key().checkout_root().join("alpha.txt")).unwrap(),
        "base alpha\n",
    );
}

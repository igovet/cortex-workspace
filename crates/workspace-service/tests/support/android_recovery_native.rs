use super::handoff_pump::{events, wait, DIAGNOSTIC};
use super::main_review_lease::{git, runtime_task, start};
use super::*;
use cortex_core::store::documents::{Publication, Publisher};

const QUESTION: &str = "How should the Android recovery continue?";
const ANSWER: &str = "Try again in this task";
const REMOVED: &str = "android/Legacy.kt";
const CREATED: &str = "android/Native.kt";

fn retained_android_worktrees(store: &Store, task: &str, directory: &Path) -> CoreResult<String> {
    use cortex_core::{
        lifecycle::event_tx, ownership::OwnerEpoch, workspace::worktrees::assignments,
    };
    let owner = store.write(|db| {
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [task],
            |row| Ok(OwnerEpoch { owner:row.get(0)?, epoch:row.get(1)? }))?;
        db.execute("UPDATE pending_questions SET status='cancelled' WHERE task_id=? AND status='open'", [task])?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [task])?;
        for (node, assignment, scope) in [
            ("android_glue", "fixture-android-r1", json!(["android"])),
            ("emu_setup", "fixture-emu-r1", json!(["emulator.txt"])),
        ] {
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,?,'worker-general','Native Android work',
                '[]',?,'execution','running',?,NULL)", (task,node,scope.to_string(),assignment))?;
            event_tx(db, task, "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"revision":1,"node":node,"assignment_ref":assignment,"ordinary_isolation":true}))?;
        }
        Ok(owner)
    })?;
    let android = assignments::provision(store, task, &owner, "fixture-android-r1", directory)?;
    assignments::provision(store, task, &owner, "fixture-emu-r1", directory)?;
    std::fs::remove_file(android.path().join(REMOVED))?;
    std::fs::write(android.path().join(CREATED), "replacement Android source\n")?;
    for index in 0..11 {
        std::fs::write(
            android.path().join(format!("android/module-{index}.rs")),
            "new module\n",
        )?;
    }

    let publisher = Publisher::new(store);
    let draft = publisher.create_draft(
        task,
        &owner.owner,
        "implementation",
        "retained-android-draft",
    )?;
    publisher.write_draft(
        task, &owner.owner, &draft.draft_id,
        &format!("{}\n\n# Android implementation\n\nReplaced the legacy source and updated eleven modules.\n",
            draft.markdown.lines().next().unwrap()),
    )?;
    let report = publisher.publish(
        task,
        &owner.owner,
        &draft.draft_id,
        "retained-android-report",
        Publication {
            title: "Native Android glue",
            summary: "Replace the legacy implementation",
            author: "worker-general",
            source_revision: 0,
            artifacts: json!([]),
        },
    )?;
    store.write(|db| {
        let outcomes = json!([
            {"id":"distinct_ids","statement":"Keep separate package IDs"},
            {"id":"native_apk_build","statement":"Build the native APK"},
            {"id":"host_tests","statement":"Cover the remaining host check"},
        ]);
        let prior = json!({"outcomes":outcomes,"tasks":[{"id":"android_glue",
            "role":"worker-general","scope":["android"],"delivers":["distinct_ids","native_apk_build"]}]});
        event_tx(db, task, "PLAN_ACCEPTED", json!({"revision":1,"plan":prior}))?;
        for (assignment, attempt) in [
            ("fixture-android-r1","fixture-android-attempt"),
            ("fixture-emu-r1","fixture-emulator-attempt"),
        ] {
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                VALUES (?,?,?,'worker-general','ready','terminated',?,'now','now')",
                (assignment,task,attempt,owner.epoch))?;
            db.execute("INSERT INTO capacity_reservations
                VALUES (?,?,?,?,?,'worker','released','now','now','process_exited')",
                (attempt,task,task,assignment,attempt))?;
        }
        let result = json!({"status":"completed","report_ref":report.report_id,"node":"android_glue"});
        db.execute("UPDATE runtime_nodes SET status='completed',result_json=?
            WHERE task_id=? AND assignment_ref='fixture-android-r1'", (result.to_string(),task))?;
        db.execute("UPDATE runtime_nodes SET status='cancelled' WHERE task_id=? AND assignment_ref='fixture-emu-r1'", [task])?;
        event_tx(db, task, "WORKER_COMPLETED", json!({
            "revision":1,"node":"android_glue","assignment_ref":"fixture-android-r1","result":result
        }))?;
        let failed = event_tx(db, task, "NATIVE_DRIVER_STOPPED", json!({
            "revision":1,"reason":"assignment_worktree_unsupported_patch"
        }))?;
        event_tx(db, task, "AUTOMATIC_CONTINUATION", json!({
            "revision":1,"reason":"assignment_worktree_unsupported_patch","strategy":"repair",
            "events":[{"id":failed,"type":"NATIVE_DRIVER_STOPPED"}],
        }))?;
        let replacement = json!({"outcomes":outcomes,"tasks":[{"id":"glue_port",
            "role":"worker-general","scope":["android"],"delivers":["distinct_ids","native_apk_build","host_tests"]}]});
        db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=2,plan_json=? WHERE task_id=?",
            (replacement.to_string(),task))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,2,'glue_port','worker-general','Remaining work',
            '[]','[\"android\"]','execution','cancelled',NULL,NULL)", [task])?;
        event_tx(db, task, "PLAN_ACCEPTED", json!({"revision":2,"plan":replacement}))?;
        event_tx(db, task, "NATIVE_DRIVER_STOPPED", json!({
            "revision":2,"reason":"assignment_worktree_unintegrated"
        }))?;
        Ok(())
    })?;
    Ok(report.report_id)
}

pub(super) async fn run() -> CoreResult<()> {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let isolated = fixture.0.join("isolated");
    std::fs::create_dir(&isolated)?;
    std::fs::set_permissions(&isolated, std::fs::Permissions::from_mode(0o700))?;
    std::fs::create_dir(root.join("android"))?;
    std::fs::write(root.join("scenario.txt"), "android-checkout-recovery")?;
    std::fs::write(root.join(REMOVED), "original Android source\n")?;
    std::fs::write(
        root.join("expected-native.txt"),
        "replacement Android source\n",
    )?;
    std::fs::write(root.join("emulator.txt"), "unchanged emulator\n")?;
    for index in 0..11 {
        std::fs::write(
            root.join(format!("android/module-{index}.rs")),
            "base module\n",
        )?;
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Android Fixture",
            "-c",
            "user.email=android@invalid",
            "commit",
            "-qm",
            "Android fixture",
        ],
    );
    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":isolated}).to_string(),
    )?;
    let first = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = first.register(&root, "Android recovery fixture").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    first.activate(&project).await?;
    let first_runner = tokio::spawn(first.clone().serve());
    let card = start(
        &first,
        &project,
        "Build the native Android platform",
        "native-android",
    )
    .await?;
    let store = fixture.store();
    let task = runtime_task(&store, &card).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), task.clone()));
    wait(
        "the fixture's initial coordinator exits to its question",
        || {
            events(&store, &task, "NATIVE_TURN_SETTLED")
                .last()
                .and_then(|_| {
                    events(&store, &task, "USER_QUESTION_REQUESTED")
                        .last()
                        .cloned()
                })
        },
    )
    .await;
    first.stop().await?;
    first_runner.await.unwrap()?;
    drop(first);
    let report = retained_android_worktrees(&store, &task, &isolated)?;
    let execution: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT execution_id FROM workspace_tasks WHERE task_id=?",
            [&card],
            |row| row.get(0),
        )?)
    })?;

    let waiting = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
    waiting.activate(&project).await?;
    let waiting_runner = tokio::spawn(waiting.clone().serve());
    let waiting_event = wait(
        "the coordinator records the Android revision-two owner question",
        || {
            events(&store, &task, "USER_QUESTION_REQUESTED")
                .into_iter()
                .find(|(_, value)| value["revision"] == 2 && value["question"] == QUESTION)
        },
    )
    .await;
    wait("the Android revision-two coordinator turn settles", || {
        events(&store, &task, "NATIVE_TURN_SETTLED")
            .into_iter()
            .find(|(id, _)| *id > waiting_event.0)
    })
    .await;
    assert!(root.join(REMOVED).exists());
    assert!(!root.join(CREATED).exists());
    assert!(events(&store, &task, "USER_ANSWER_RECEIVED").is_empty());
    assert!(events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED").is_empty());
    waiting.stop().await?;
    waiting_runner.await.unwrap()?;
    drop(waiting);
    drop(store);

    let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
    resumed.activate(&project).await?;
    let resumed_runner = tokio::spawn(resumed.clone().serve());
    let store = fixture.store();
    let page = resumed
        .workspace(json!({"protocol":{"major":1,"minor":8},
        "projectId":project,"requestId":"android-existing-question","operation":"decisions.list",
        "target":execution,"cursor":null,"limit":100}))
        .await?;
    let decision = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["questionId"] == waiting_event.1["question_id"])
        .expect("retained owner question");
    assert_eq!(decision["status"], "pending");
    let option = decision["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["label"] == ANSWER)
        .expect("exact retry option");
    let mut answer = command(
        &project,
        "decisions.answer",
        decision["decisionId"].clone(),
        "answer-retained-android",
        json!({
            "executionId":execution,"acpSessionId":decision["acpSessionId"],"batchId":null,"answers":[{
                "decisionId":decision["decisionId"],"questionId":decision["questionId"],
                "expectedVersion":decision["version"],"optionId":option["optionId"],"text":"","attachments":[]
            }]
        }),
    );
    answer["expectedVersion"] = decision["version"].clone();
    answer["ownerEpoch"] = decision["ownerEpoch"].clone();
    let receipt = resumed.workspace(answer.clone()).await?;
    assert_eq!(resumed.workspace(answer).await?, receipt);

    let integrated = wait(
        "Android revision-one result lands before the replacement worker",
        || {
            events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED")
                .into_iter()
                .find(|(_, value)| value["assignment_ref"] == "fixture-android-r1")
        },
    )
    .await;
    wait(
        "the replacement worker runs only the remaining host check",
        || {
            events(&store, &task, "WORKER_COMPLETED")
                .into_iter()
                .find(|(id, _)| *id > integrated.0 && root.join("android/host-check.txt").exists())
        },
    )
    .await;
    assert_eq!(integrated.1["revision"], 1);
    assert_eq!(integrated.1["paths"].as_array().unwrap().len(), 13);
    assert_eq!(integrated.1["removed_paths"], json!([REMOVED]));
    assert_eq!(events(&store, &task, "USER_ANSWER_RECEIVED").len(), 1);
    assert_eq!(
        events(&store, &task, "ASSIGNMENT_WORKTREE_RETIRED").len(),
        1
    );
    let claims: Vec<_> = events(&store, &task, "ASSIGNMENT_CREATED")
        .into_iter()
        .filter(|(_, event)| {
            matches!(
                event["node"].as_str(),
                Some("glue_port" | "android_glue" | "emu_setup")
            )
        })
        .collect();
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert!(claims[0].0 > integrated.0);
    assert_eq!(claims[0].1["node"], "glue_port");
    let revision = claims[0].1["revision"].as_i64().unwrap();
    assert_eq!(revision, 3);
    let plan = events(&store, &task, "PLAN_ACCEPTED")
        .into_iter()
        .find(|(_, event)| event["revision"] == revision)
        .unwrap();
    let baseline = events(&store, &task, "EXECUTION_BASELINE")
        .into_iter()
        .find(|(_, event)| event["revision"] == revision)
        .unwrap();
    assert!(plan.0 < baseline.0 && baseline.0 < integrated.0);
    assert!(!root.join(REMOVED).exists());
    assert_eq!(
        std::fs::read_to_string(root.join(CREATED))?,
        "replacement Android source\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("emulator.txt"))?,
        "unchanged emulator\n"
    );
    assert!(store.read(|db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN reports r
            ON r.task_id=n.task_id AND r.id=json_extract(n.result_json,'$.report_ref')
            WHERE n.task_id=? AND n.assignment_ref='fixture-android-r1' AND r.id=?)",
            (&task, &report),
            |row| row.get::<_, bool>(0),
        )?)
    })?);
    resumed.stop().await?;
    resumed_runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    println!("android_checkout_native_recovery ... ok");
    Ok(())
}

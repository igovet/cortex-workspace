//! Task-bound verification reads through the public machine entry point.
use cortex_core::{lifecycle, workspace, OpenMode, ProjectKey, Store, StoreChannel};
use serde_json::{json, Value};
use std::{fs, sync::Arc, time::Duration};
use workspace_service::{native_runtime::UnqualifiedRoutes, Config, LaunchSpec, Service};

#[tokio::test]
async fn verification_run_machine_read_is_task_bound() {
    let base = std::env::temp_dir().join(format!("verification-read-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(base.clone());
    let root = base.join("project");
    fs::create_dir(&root).unwrap();
    let service = Service::bind_native(
        Config {
            runtime_dir: base.join("runtime"),
            state_dir: base.join("state"),
            allowed_root: base.clone(),
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(1),
            event_capacity: 16,
        },
        Arc::new(UnqualifiedRoutes),
    )
    .await
    .unwrap();
    let project = service.register(&root, "Fixture").await.unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await.unwrap();
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    let store = Store::open(
        ProjectKey::new(&root, channel).unwrap(),
        OpenMode::RuntimeValidate,
    )
    .unwrap();
    let actor = format!("uid:{}", unsafe { libc::geteuid() });
    let draft = workspace::create_draft(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":28},"projectId":project,"actorId":actor,"operation":"tasks.create",
        "requestId":"create","target":project,"expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Verification"}
    })).unwrap().receipt["target"].as_str().unwrap().to_owned();
    let start = workspace::start_native(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":28},"projectId":project,"actorId":actor,"operation":"tasks.start",
        "requestId":"start","target":draft,"expectedVersion":"1","ownerEpoch":null,"payload":{}
    })).unwrap();
    let task = start["task"].as_str().unwrap();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id=?", (json!({"tasks":[{"id":"step","role":"worker-general","objective":"Plan detail"}]}).to_string(), task))?;
            lifecycle::event_tx(
                db,
                task,
                "NATIVE_COMMAND_STARTED",
                json!({"ref":"a","argv":["one"],"verificationRun":"run-a"}),
            )?;
            lifecycle::event_tx(
                db,
                task,
                "NATIVE_COMMAND_STARTED",
                json!({"ref":"b","argv":["two"],"verificationRun":"run-b"}),
            )?;
            Ok(())
        })
        .unwrap();
    let snapshot = service
        .machine(
            serde_json::from_value(json!({
                "op":"product.facts","projectId":project,
                "params":{"taskIds":[draft],"verificationSummaryOnly":true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let task_view = &snapshot["result"]["product"]["tasks"][&draft];
    assert!(
        task_view.get("verificationCommands").is_none(),
        "{task_view}"
    );
    assert_eq!(task_view["verificationRuns"].as_array().unwrap().len(), 2);
    let legacy = service
        .machine(
            serde_json::from_value(
                json!({"op":"product.facts","projectId":project,"params":{"taskIds":[draft]}}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        legacy["result"]["product"]["tasks"][&draft]["workerPlan"]["nodes"][0]["title"],
        "Plan detail"
    );
    let compact = service.machine(serde_json::from_value(json!({"op":"product.facts","projectId":project,"params":{"taskIds":[draft],"planSummaryOnly":true}})).unwrap()).await.unwrap();
    let summary = &compact["result"]["product"]["tasks"][&draft]["workerPlan"];
    assert_eq!(summary["total"], 1);
    assert_eq!(summary["done"], 0);
    assert!(summary.get("nodes").is_none());
    store.write(|db| {
        db.execute("INSERT INTO runtime_nodes SELECT task_id,revision,'step','worker-general','Plan detail','[]','[]','execution','running','plan-assignment',NULL FROM runtime_tasks WHERE task_id=?", [task])?;
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at) VALUES ('plan-assignment',?,'plan-attempt','worker-general','ready','ready',1,'now','now')", [task])?;
        Ok(())
    }).unwrap();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id=? AND node_id='step'",
                [task],
            )?;
            Ok(())
        })
        .unwrap();
    let progressed = service.machine(serde_json::from_value(json!({"op":"product.facts","projectId":project,"params":{"taskIds":[draft],"planSummaryOnly":true}})).unwrap()).await.unwrap();
    assert_eq!(
        progressed["result"]["product"]["tasks"][&draft]["workerPlan"]["done"],
        1
    );
    let call = |params: Value| {
        serde_json::from_value(json!({"op":"workers","projectId":project,"params":params})).unwrap()
    };
    let plan = service
        .machine(call(json!({"taskId":draft,"planDetail":true})))
        .await
        .unwrap();
    assert_eq!(plan["result"]["nodes"][0]["title"], "Plan detail");
    assert_eq!(plan["result"]["nodes"][0]["workerId"], "plan-assignment");
    assert_eq!(
        service
            .machine(call(json!({"taskId":"missing","planDetail":true})))
            .await
            .unwrap_err()
            .to_string(),
        "invalid_task"
    );
    let other = workspace::create_draft(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":28},"projectId":project,"actorId":actor,"operation":"tasks.create",
        "requestId":"create-other","target":project,"expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Other task"}
    })).unwrap().receipt["target"].as_str().unwrap().to_owned();
    workspace::start_native(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":28},"projectId":project,"actorId":actor,"operation":"tasks.start",
        "requestId":"start-other","target":other,"expectedVersion":"1","ownerEpoch":null,"payload":{}
    })).unwrap();
    assert!(service
        .machine(call(json!({"taskId":other,"planDetail":true})))
        .await
        .unwrap()["result"]
        .is_null());
    let reply = service
        .machine(call(
            json!({"taskId":draft,"verificationRun":{"runId":"run-a"}}),
        ))
        .await
        .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["commands"].as_array().unwrap().len(), 1);
    assert_eq!(reply["result"]["commands"][0]["text"], "one");
    let missing = service
        .machine(call(
            json!({"taskId":draft,"verificationRun":{"runId":"missing"}}),
        ))
        .await;
    assert_eq!(
        missing.unwrap_err().to_string(),
        "verification_run_not_found"
    );
    service.stop().await.unwrap();
    drop(store);
    drop(service);
}

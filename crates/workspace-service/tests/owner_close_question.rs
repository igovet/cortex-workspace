use serde_json::json;
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};
use workspace_service::{Config, LaunchSpec, Service};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_root() -> Scratch {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        std::env::temp_dir().join(format!("cortex-owner-close-{}-{nonce}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let scratch = Scratch(path);
    fs::create_dir(scratch.0.join("repo")).unwrap();
    scratch
}

#[tokio::test]
async fn coordinator_typed_close_is_terminal_and_idempotent_through_service() {
    let scratch = temp_root();
    let base = &scratch.0;
    let root = base.join("repo");
    let service = Service::bind(Config {
        runtime_dir: base.join("run"),
        state_dir: base.join("state"),
        allowed_root: base.clone(),
        launch: LaunchSpec::bare(),
        request_timeout: Duration::from_secs(10),
        shutdown_timeout: Duration::from_millis(100),
        event_capacity: 16,
    })
    .await
    .unwrap();
    let project_id = service.register(&root, "typed-close").await.unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project_id).await.unwrap();

    let store = cortex_core::Store::open(
        cortex_core::ProjectKey::new(
            &root,
            if workspace_protocol::channel::current().is_dev() {
                cortex_core::StoreChannel::Dev
            } else {
                cortex_core::StoreChannel::Release
            },
        )
        .unwrap(),
        cortex_core::OpenMode::Initialize,
    )
    .unwrap();
    store
        .write(|db| {
            db.execute(
                "INSERT INTO workspace_tasks(task_id,project_id,description,version,created_at) VALUES ('t1',?,'Typed close',1,'now')",
                [&project_id],
            )?;
            db.execute(
                "INSERT INTO tasks VALUES ('r1',?,'now')",
                [root.to_str().unwrap()],
            )?;
            db.execute(
                "INSERT INTO runtime_tasks(task_id,state,goal,blocker,synthesis,revision,created_at,updated_at) VALUES ('r1','PLANNING','Typed close','project_unobservable_too_many_paths','unverified: project_unobservable_too_many_paths',119,'now','now')",
                [],
            )?;
            db.execute(
                "INSERT INTO task_owners VALUES ('r1','owner',1,'now')",
                [],
            )?;
            db.execute(
                "INSERT INTO acp_host_sessions VALUES ('s1',?,'r1','{}','{}','[]','now',NULL)",
                [root.to_str().unwrap()],
            )?;
            db.execute(
                "INSERT INTO workspace_executions VALUES ('e1','t1','r1','s1',1,1,'now')",
                [],
            )?;
            db.execute(
                "UPDATE workspace_tasks SET execution_id='e1' WHERE task_id='t1'",
                [],
            )?;
            cortex_core::lifecycle::event_tx(
                db,
                "r1",
                "TASK_CREATED",
                json!({"execution_host":"rust"}),
            )?;
            cortex_core::lifecycle::skill_proposals::request(
                db,
                &root,
                "r1",
                "coord-channel",
                "coord-close",
                &json!({"question":"Close this task?","options":["Close task as is","Continue working"],"recommended":1,"owner_action":"close_as_is"}),
            )?;
            Ok(())
        })
        .unwrap();

    let listed = service
        .workspace(json!({
            "protocol":{"major":1,"minor":8}, "projectId":project_id,
            "requestId":"list-close", "operation":"decisions.list", "target":"e1",
            "cursor":null, "limit":20
        }))
        .await
        .unwrap_or_else(|error| panic!("list failed: {error}"));
    let decision = &listed["items"][0];
    assert_eq!(decision["askedBy"], "coordinator", "{listed}");
    assert_eq!(decision["ownerAction"], "close_as_is", "{listed}");
    let option = decision["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["action"] == "close_as_is")
        .unwrap();
    let answer = json!({
        "protocol":{"major":1,"minor":8}, "projectId":project_id,
        "requestId":"answer-close", "operation":"decisions.answer",
        "target":decision["decisionId"], "expectedVersion":decision["version"],
        "ownerEpoch":decision["ownerEpoch"],
        "payload":{"executionId":"e1","acpSessionId":"s1","batchId":null,
            "answers":[{"decisionId":decision["decisionId"],"questionId":decision["questionId"],
                "expectedVersion":decision["version"],"optionId":option["optionId"],
                "text":option["label"]}]}
    });
    let first = service
        .workspace(answer.clone())
        .await
        .unwrap_or_else(|error| panic!("answer failed: {error}"));
    assert_eq!(first["outcome"], "recorded", "{first}");
    assert_eq!(service.workspace(answer).await.unwrap(), first);
    store
        .read(|db| {
            let state: String = db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id='r1'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(state, "CANCELLED");
            let resolved: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='r1' AND type='OWNER_TASK_RESOLVED'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(resolved, 1);
            let disposition: String = db.query_row(
                "SELECT json_extract(payload_json,'$.disposition') FROM runtime_events WHERE task_id='r1' AND type='OWNER_TASK_RESOLVED'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(disposition, "owner_close_as_is");
            let certified: bool = db.query_row(
                "SELECT json_extract(payload_json,'$.certified') FROM runtime_events
                 WHERE task_id='r1' AND type='OWNER_TASK_RESOLVED'",
                [],
                |row| row.get(0),
            )?;
            assert!(!certified);
            let limitation: (String, i64) = db.query_row(
                "SELECT synthesis, revision FROM runtime_tasks WHERE task_id='r1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(limitation, ("unverified: project_unobservable_too_many_paths".to_owned(), 119));
            let questions: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='r1' AND type='USER_QUESTION_REQUESTED'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(questions, 1);
            let replans: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='r1' AND type IN ('TASK_REOPENED','PLAN_CREATED','REVIEW_STARTED','REPLAN_REQUEST_ACCEPTED')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(replans, 0);
            let nodes: i64 = db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE task_id='r1'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(nodes, 0);
            Ok(())
        })
        .unwrap();
    service.stop().await.unwrap();
}

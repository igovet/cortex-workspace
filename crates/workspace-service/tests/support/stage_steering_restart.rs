use super::*;
use sha2::{Digest, Sha256};

const REQUEST: &str = "stage-only-owner-input";
const MESSAGE: &str = "Сделай только для stage";

async fn observe(root: &Path, store: &Store, boundary: &str, sql: &str) {
    let wait = tokio::time::timeout(Duration::from_secs(12), async {
        while !store
            .read(|db| Ok(db.query_row(sql, [], |row| row.get::<_, bool>(0))?))
            .unwrap()
        {
            if let Ok(refusal) = std::fs::read_to_string(root.join(".git/steer-fixture-refused")) {
                panic!("stage steering did not reach {boundary}; fixture MCP refusal: {refusal}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if wait.is_err() {
        let events = store.read(|db| Ok(db.prepare(
            "SELECT type, coalesce(json_extract(payload_json,'$.state'),json_extract(payload_json,'$.reason'),'')
             FROM runtime_events ORDER BY id DESC LIMIT 25"
        )?.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)).unwrap();
        panic!("stage steering did not reach {boundary}; recent events: {events:?}");
    }
}

pub(super) async fn run() {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    for (name, content) in [
        ("scenario.txt", "stage-steering-hold"),
        ("expected-stage.txt", "stage-only"),
        ("expected-work.txt", "after"),
    ] {
        std::fs::write(root.join(name), content).unwrap();
    }
    let service = Service::bind_native(fixture.config(), Arc::new(Routes))
        .await
        .unwrap();
    let registered = service.register(&root, "Stage steering").await.unwrap();
    let project = registered["projectId"].as_str().unwrap();
    service.activate(project).await.unwrap();
    let runner = tokio::spawn(service.clone().serve());
    let store = fixture.store();
    let created = service.workspace(command(project, "tasks.create", json!(project), "create",
        json!({"description":"Write the normal work and stage outputs","checkout":{"kind":"main"}}))).await.unwrap();
    let card = created["target"].as_str().unwrap();
    let started = service
        .workspace(command(
            project,
            "tasks.start",
            created["target"].clone(),
            "start",
            json!({}),
        ))
        .await
        .unwrap();
    let execution = started["target"].as_str().unwrap();

    observe(
        &root,
        &store,
        "running dependency",
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes AS stage
        JOIN runtime_nodes AS work USING(task_id,revision)
        WHERE work.node_id='work' AND work.status='running' AND stage.node_id='stage'
        AND stage.status='pending' AND stage.assignment_ref IS NULL)",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !root.join(".git/stage-steering-dependency-held").exists() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("the first work prompt did not reach its peer");
    let task: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT runtime_task_id FROM workspace_executions WHERE execution_id=?",
                [execution],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    service
        .prompt_execution(project, execution, MESSAGE, Some(REQUEST), json!([]))
        .await
        .unwrap();
    observe(&root, &store, "live steering handoff", "SELECT EXISTS(SELECT 1 FROM runtime_events
        WHERE type='STEERING_DELIVERED' AND json_extract(payload_json,'$.request')='stage-only-owner-input')").await;

    let get_page = async |service: &Service| {
        read_page(service, json!({"protocol":{"major":2,"mapping":2},"requestId":"stage-page",
            "projectId":project,"operation":"tasks.page","payload":{"target":project,"cursor":null,"limit":50}})).await
    };
    let get_row = |page: Value| {
        page["data"]["value"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["taskId"] == card)
            .expect("same task on Workspace page")
            .clone()
    };
    assert_eq!(get_row(get_page(&service).await)["executionId"], execution);
    observe(
        &root,
        &store,
        "active execution before shutdown",
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE state='EXECUTING')",
    )
    .await;
    assert!(!root.join("stage.txt").exists());
    let elapsed = std::time::Instant::now();
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
    drop(service);

    assert!(!root.join("stage.txt").exists());
    let restart_boundary: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT max(id) FROM runtime_events WHERE task_id=?",
                [&task],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    // Drop the test peer's gate only after the old service has stopped.
    std::fs::write(root.join(".git/stage-steering-release"), "").unwrap();
    let service = Service::bind_native(fixture.config(), Arc::new(Routes))
        .await
        .unwrap();
    service.activate(project).await.unwrap();
    let runner = tokio::spawn(service.clone().serve());
    let restart_ms = elapsed.elapsed().as_millis();
    assert_eq!(get_row(get_page(&service).await)["executionId"], execution);

    observe(
        &root,
        &store,
        "post-restart outcome",
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks
        WHERE state IN ('COMPLETED','FAILED','CANCELLED','WAITING_USER'))",
    )
    .await;
    orch_metrics::capture("F3", &store, project, card, execution, &task, &[REQUEST]);
    assert_eq!(
        std::fs::read_to_string(root.join("stage.txt")).unwrap(),
        "stage-only"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("work.txt")).unwrap(),
        "after"
    );

    let count = |sql: &str| {
        store
            .read(|db| Ok(db.query_row(sql, [&task], |row| row.get::<_, i64>(0))?))
            .unwrap()
    };
    assert_eq!(
        count("SELECT count(*) FROM runtime_tasks WHERE task_id=? AND state='COMPLETED'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='OWNER_TASK_RESUMED'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='USER_STEERING'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED'"),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='STEERING_HANDED'
        AND json_extract(payload_json,'$.request')='stage-only-owner-input'"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='STEERING_DELIVERED'
        AND json_extract(payload_json,'$.request')='stage-only-owner-input'"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='PLAN_AMENDED'
        AND json_extract(payload_json,'$.source_request')='stage-only-owner-input'
        AND json_array_length(payload_json,'$.nodes.added')=0
        AND json_array_length(payload_json,'$.nodes.changed')=1
        AND json_extract(payload_json,'$.nodes.changed[0]')='stage'
        AND json_array_length(payload_json,'$.nodes.cancelled')=0"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='NATIVE_PROJECT_WRITTEN'
            AND json_extract(payload_json,'$.path')='stage.txt'"
        ),
        1
    );
    let writes: Vec<(i64, String, String)> = store.read(|db| {
        Ok(db.prepare("SELECT e.id,n.node_id,json_extract(e.payload_json,'$.sha256') FROM runtime_events e
            JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
            JOIN runtime_nodes n ON n.task_id=e.task_id AND n.assignment_ref=c.assignment_id
            WHERE e.task_id=? AND e.type='NATIVE_PROJECT_WRITTEN' AND json_extract(e.payload_json,'$.path')='stage.txt'
            ORDER BY e.id")?.query_map([&task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect::<Result<_, _>>()?)
    }).unwrap();
    let digest = format!("{:x}", Sha256::digest(b"stage-only"));
    assert!(
        matches!(writes.as_slice(), [(id, node, observed)]
            if *id > restart_boundary && node == "stage" && observed == &digest),
        "expected one stage executor write after restart"
    );
    assert_eq!(
        count("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='VERIFICATION_PASSED'"),
        1
    );
    assert_eq!(count("SELECT count(*) FROM runtime_nodes WHERE task_id=? AND node_id='stage'
        AND status='completed' AND json_extract(result_json,'$.summary')='Stage output: stage-only'"), 1);
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND node_id='work'
        AND status='completed' AND objective='Write the independent output'"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM runtime_tasks WHERE task_id=?
        AND instr(synthesis,'Stage output: stage-only')>0"
        ),
        1
    );
    println!(
        "stage steering restart: shutdown through reactivation {restart_ms} ms, one owner input, one stage amendment, one post-restart stage write, stage result retained"
    );
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
}

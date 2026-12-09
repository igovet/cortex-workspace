//! No-paid service pump coverage with real scripted ACP peers.
use super::handoff_pump::{events, node, wait, DIAGNOSTIC};
use super::*;
use rusqlite::OptionalExtension;

pub(super) async fn run(checkpoint: bool, restart: bool) -> CoreResult<()> {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let scenario = if checkpoint {
        "dependency-fixture-checkpoint"
    } else {
        "dependency-fixture-live"
    };
    std::fs::write(root.join("scenario.txt"), format!("{scenario}-hold"))?;
    let mut service = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
    let project = service.register(&root, "Dependency pump").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await?;
    let mut runner = tokio::spawn(service.clone().serve());
    let made = service.workspace(command(
        &project, "tasks.create", json!(project), "create",
        json!({"description":"Consume an independently verified producer report","checkout":{"kind":"main"}}),
    )).await?;
    let card = made["target"].as_str().unwrap();
    service
        .workspace(command(
            &project,
            "tasks.start",
            made["target"].clone(),
            "start",
            json!({}),
        ))
        .await?;
    let store = fixture.store();
    let task = wait("runtime dependency task", || {
        store.read(|db| {
            Ok(db.query_row(
                "SELECT e.runtime_task_id FROM workspace_tasks w JOIN workspace_executions e USING(execution_id)
                 WHERE w.project_id=? AND w.task_id=?",
                (&project, card), |r| r.get::<_, String>(0),
            ).optional()?)
        }).unwrap()
    }).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), task.clone()));
    let linked = wait(
        "dependency linked while the consumer prompt is still open",
        || {
            events(&store, &task, "WORKER_WAIT_CHANGED")
                .into_iter()
                .find(|(_, value)| value["kind"] == "dependency" && value["decision"] == "linked")
        },
    )
    .await;
    let before = node(&store, &task, "consumer").unwrap();
    assert_eq!(before.0, "running");
    assert_eq!(linked.1["assignment_ref"].as_str(), before.1.as_deref());
    assert_eq!(linked.1["producer"], "producer");
    let before_session = wait("consumer prompt held after signalling", || {
        std::fs::read_to_string(root.join(".git/dependency-fixture-consumer"))
            .ok()
            .filter(|value| !value.is_empty())
    })
    .await;
    assert!(!root.join(".git/dependency-fixture-delivery").exists());
    if checkpoint {
        assert_eq!(node(&store, &task, "producer").unwrap().0, "pending");
    } else {
        wait("producer completes and releases capacity before the consumer prompt ends", || {
            store.read(|db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN delegation_provisioning p
                       ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                     JOIN capacity_reservations r ON r.task_id=p.task_id AND r.attempt_id=p.attempt_id
                     WHERE n.task_id=? AND n.node_id='producer' AND n.status='completed'
                       AND p.status='terminated' AND r.state='released')",
                    [&task], |row| row.get::<_, bool>(0),
                )?)
            }).unwrap().then_some(())
        })
        .await;
    }

    let producer_block = root.join(".git/dependency-fixture-producer-block");
    if restart {
        std::fs::write(&producer_block, "")?;
    }
    std::fs::write(root.join("scenario.txt"), format!("{scenario}-go"))?;
    if restart {
        wait(
            "producer result accepted with consumer checkpoint parked",
            || {
                (root.join(".git/dependency-fixture-producer").exists()
                    && node(&store, &task, "producer")
                        .is_some_and(|(status, _, _)| status == "completed")
                    && node(&store, &task, "consumer")
                        .is_some_and(|(status, _, _)| status == "pending"))
                .then_some(())
            },
        )
        .await;
        service.stop().await?;
        runner.await.unwrap()?;
        drop(service);
        assert_eq!(node(&store, &task, "consumer").unwrap().0, "pending");
        assert_eq!(node(&store, &task, "producer").unwrap().0, "completed");
        assert!(!root.join(".git/dependency-fixture-delivery").exists());
        std::fs::remove_file(producer_block)?;
        service = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
        service.activate(&project).await?;
        runner = tokio::spawn(service.clone().serve());
    }
    let after_session = wait("producer report delivered to consumer", || {
        std::fs::read_to_string(root.join(".git/dependency-fixture-delivery"))
            .ok()
            .filter(|value| !value.is_empty())
    })
    .await;
    wait("consumer result accepted", || {
        node(&store, &task, "consumer")
            .is_some_and(|(status, _, _)| status == "completed")
            .then_some(())
    })
    .await;
    let after = node(&store, &task, "consumer").unwrap();
    assert_eq!(after.2, before.2);
    assert_eq!(
        events(&store, &task, "DEPENDENCY_COORDINATOR_STARTED").len(),
        1,
        "request replay created another coordinator turn"
    );
    let assignments: Vec<_> = events(&store, &task, "ASSIGNMENT_CREATED")
        .into_iter()
        .filter(|(_, row)| row["node"] == "consumer")
        .collect();
    assert_eq!(
        events(&store, &task, "ASSIGNMENT_CREATED")
            .iter()
            .filter(|(_, row)| row["node"] == "producer")
            .count(),
        1,
        "accepted producer ran again"
    );
    if checkpoint {
        assert_ne!(before_session, after_session);
        assert_ne!(before.1, after.1);
        assert_eq!(assignments.len(), 2);
        let parked = wait("checkpoint parked", || {
            events(&store, &task, "WORKER_WAIT_CHANGED")
                .into_iter()
                .find(|(_, row)| row["status"] == "parked" && row["wait_id"] == linked.1["wait_id"])
        })
        .await;
        assert!(parked.0 < assignments[1].0);
    } else {
        assert_eq!(before_session, after_session);
        assert_eq!(before.1, after.1);
        assert_eq!(assignments.len(), 1);
        let deliveries: Vec<_> = events(&store, &task, "WORKER_CONTINUATION_STARTED")
            .into_iter()
            .filter(|(_, row)| row["wait_id"] == linked.1["wait_id"])
            .collect();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(
            deliveries[0].1["assignment_ref"].as_str(),
            before.1.as_deref()
        );
    }
    service.stop().await?;
    runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    Ok(())
}

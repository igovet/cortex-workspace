#![cfg(all(target_os = "linux", feature = "local"))]

use std::{
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    process::Command,
    sync::Arc,
    time::Duration,
};
use workspace_client::Connector;
use workspace_client_core::{
    client::{
        ClientEvent, ClientInbox, ClientReply, ClientRequest, InboxError, RequestId,
        WorkspaceClient,
    },
    model::{ConnectionState, ProjectKey, ProjectionUpdate, ReadScope, StoreInput},
    transport::{LocalConfig, LocalConnector, RuntimeClient},
};
use workspace_protocol::core::{CoreCommand, RequestEnvelope, TaskText};
use workspace_service::{native_runtime::UnqualifiedRoutes, Config, LaunchSpec, Service};

async fn event(inbox: &mut ClientInbox, filter: impl Fn(&ClientEvent) -> bool) -> ClientEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match inbox.try_recv() {
                Ok(event) if filter(&event) => return event,
                Ok(_) => {}
                Err(InboxError::Empty) => tokio::time::sleep(Duration::from_millis(2)).await,
                Err(InboxError::Closed) => panic!("client worker stopped"),
            }
        }
    })
    .await
    .expect("expected event did not arrive")
}

async fn reply(inbox: &mut ClientInbox, id: RequestId) -> ClientReply {
    match event(
        inbox,
        |e| matches!(e, ClientEvent::Reply { request, .. } if *request == id),
    )
    .await
    {
        ClientEvent::Reply { result, .. } => result.unwrap(),
        _ => unreachable!(),
    }
}

fn request(client: &RuntimeClient, value: ClientRequest) -> RequestId {
    client.try_submit(value).unwrap()
}

#[tokio::test]
async fn local_client_reads_a_seeded_dev_board_and_writes_seen_marks_through_the_service() {
    assert!(workspace_protocol::channel::current().is_dev());
    let fixture = tempfile::tempdir().unwrap();
    let allowed_root = fixture.path().join("projects");
    let root = allowed_root.join("one");
    std::fs::create_dir_all(&root).unwrap();
    // The runtime's scratch root can be inside the product checkout. Give the
    // fixture its own repository so Git never resolves the enclosing checkout.
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "fixture Git command failed");
    };
    git(&["init", "--initial-branch=fixture-branch"]);
    git(&[
        "-c",
        "user.name=Workspace fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "Fixture base",
    ]);
    let service = Service::bind_native(
        Config {
            runtime_dir: fixture.path().join("runtime"),
            state_dir: fixture.path().join("state"),
            allowed_root,
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(4),
            shutdown_timeout: Duration::from_millis(200),
            event_capacity: 32,
        },
        Arc::new(UnqualifiedRoutes),
    )
    .await
    .unwrap();
    let saved = service.register(&root, "Fixture").await.unwrap();
    let project = ProjectKey {
        project_id: saved["projectId"].as_str().unwrap().into(),
        machine_id: "local-fixture".into(),
    };
    service.activate(project.project_id.as_str()).await.unwrap();
    let serving = tokio::spawn(service.clone().serve());
    let socket = service.socket_path().to_path_buf();
    let (client, mut inbox) = LocalConfig::socket_only(socket.clone())
        .start(project.machine_id.clone())
        .unwrap();
    event(&mut inbox, |e| matches!(e, ClientEvent::Connection { info, .. } if info.state == ConnectionState::Connected)).await;

    let id = request(
        &client,
        ClientRequest::Projects {
            machine: project.machine_id.clone(),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id).await, ClientReply::Projects(rows)
        if rows.len() == 1 && rows[0].id == project.project_id && rows[0].activated == Some(true))
    );

    let id = request(
        &client,
        ClientRequest::Command {
            project: project.clone(),
            request: RequestEnvelope {
                protocol: Default::default(),
                request_id: "seed-draft".into(),
                project_id: Some(project.project_id.to_string()),
                expected_version: None,
                expected_owner_epoch: None,
                body: CoreCommand::TaskCreate(TaskText {
                    task_id: project.project_id.to_string(),
                    description: "An isolated no-engine draft".into(),
                }),
            },
        },
    );
    let ClientReply::WireReceipt(receipt) = reply(&mut inbox, id).await else {
        panic!("no draft receipt");
    };
    let task = receipt.as_value()["target"].as_str().unwrap();
    assert_eq!(receipt.as_value()["outcome"], "recorded");
    let id = request(
        &client,
        ClientRequest::Board {
            project: project.clone(),
        },
    );
    let ClientReply::Store(input) = reply(&mut inbox, id).await else {
        panic!("no board");
    };
    let StoreInput::Projection { read, update } = *input else {
        panic!("no projection");
    };
    assert_eq!(read.scope, ReadScope::Project(project.clone()));
    let ProjectionUpdate::Board(board) = *update else {
        panic!("no coherent board");
    };
    let workspace_protocol::read::QueryReply::Board(page) = board.projection.data else {
        panic!("wrong reply kind");
    };
    assert!(page
        .items
        .iter()
        .any(|row| row.task_id == task && row.description == "An isolated no-engine draft"));

    let id = request(
        &client,
        ClientRequest::ProjectFacts {
            scope: ReadScope::Project(project.clone()),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id).await, ClientReply::Store(input) if matches!(*input, StoreInput::Facts(_)))
    );
    let id = request(
        &client,
        ClientRequest::SettledProjectFacts {
            scope: ReadScope::Task(workspace_client_core::model::TaskKey {
                project: project.clone(),
                task_id: task.into(),
            }),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id).await, ClientReply::Store(input)
        if matches!(&*input, StoreInput::Facts(facts)
            if facts.facts.tasks.iter().all(|row| row.task_id.as_str() == task)))
    );
    let id = request(
        &client,
        ClientRequest::RepositoryFacts {
            project: project.clone(),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id).await, ClientReply::Repository(repo)
        if repo.has_git && repo.branch.as_deref() == Some("fixture-branch"))
    );
    let id = request(
        &client,
        ClientRequest::Subscribe {
            scope: ReadScope::Project(project.clone()),
        },
    );
    let ClientReply::Subscribed(subscription) = reply(&mut inbox, id).await else {
        panic!("no live stream");
    };
    let (other, mut other_inbox) = LocalConfig::socket_only(socket.clone())
        .start(project.machine_id.clone())
        .unwrap();
    let id = request(
        &other,
        ClientRequest::SidebarMarkSeen {
            project: project.clone(),
            baseline: Some(vec![]),
            marks: vec![workspace_protocol::sidebar::Mark {
                row: format!("t:{task}"),
                code: "0123456789abcdef".into(),
            }],
        },
    );
    assert!(
        matches!(reply(&mut other_inbox, id).await, ClientReply::Store(input) if matches!(&*input, StoreInput::Sidebar { snapshot, .. } if snapshot.initialized))
    );
    event(&mut inbox, |event| {
        matches!(event, ClientEvent::Subscription { subscription: owned, input }
        if *owned == subscription && matches!(**input, StoreInput::Invalidate { .. }))
    })
    .await;
    let id = request(
        &client,
        ClientRequest::SidebarRead {
            project: project.clone(),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id).await, ClientReply::Store(input)
        if matches!(&*input, StoreInput::Sidebar { snapshot, .. } if snapshot.marks.len() == 1))
    );

    other.close();
    client.close();
    service.stop().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(4), serving)
        .await
        .unwrap()
        .unwrap();

    // The test only observes the existing connector's owner-private socket policy.
    let unsafe_dir = fixture.path().join("unsafe-socket");
    std::fs::create_dir(&unsafe_dir).unwrap();
    let unsafe_socket = unsafe_dir.join("service.sock");
    let directory = std::fs::File::open(&unsafe_dir).unwrap();
    let _listener = tokio::net::UnixListener::bind(format!(
        "/proc/self/fd/{}/service.sock",
        directory.as_raw_fd()
    ))
    .unwrap();
    std::fs::set_permissions(&unsafe_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&unsafe_socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let connector = LocalConnector::socket_only(unsafe_socket.clone());
    assert!(connector.connect().await.is_err());
    std::fs::set_permissions(&unsafe_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(connector.connect().await.is_ok());
}

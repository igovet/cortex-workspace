use super::*;
use crate::row_model::{apply, WindowModels};
use slint::{
    private_unstable_api::re_exports::{ModelChangeListener, ModelChangeListenerContainer},
    ComponentHandle, Model, VecModel,
};
use std::{
    cell::RefCell,
    fs,
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    pin::Pin,
    sync::Arc,
    thread,
    time::Duration,
};
use tokio::{net::UnixListener, sync::mpsc, task::JoinSet, time::timeout};
use workspace_client_core::{
    bootstrap::StartupState,
    diff::KeyedRows,
    model::{ConnectionState, ExecutionKey, ProjectKey, TaskKey},
    nav::router::Route,
    persist::storage::{FileStorage, Storage},
};

#[path = "../../../../crates/workspace-client-core/tests/fixtures/bootstrap.rs"]
mod fixture;

const WAIT: Duration = Duration::from_secs(8);

#[derive(Default)]
struct Notifications(RefCell<Vec<(&'static str, usize, usize)>>);

impl ModelChangeListener for Notifications {
    fn row_changed(self: Pin<&Self>, row: usize) {
        self.0.borrow_mut().push(("update", row, 1));
    }

    fn row_added(self: Pin<&Self>, row: usize, count: usize) {
        self.0.borrow_mut().push(("insert", row, count));
    }

    fn row_removed(self: Pin<&Self>, row: usize, count: usize) {
        self.0.borrow_mut().push(("remove", row, count));
    }

    fn reset(self: Pin<&Self>) {
        panic!("steady-state updates must not reset the model");
    }
}

async fn event(inbox: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    timeout(WAIT, inbox.recv()).await.unwrap().unwrap()
}

async fn refresh_finished(inbox: &mut mpsc::UnboundedReceiver<Event>, ui: &mut WindowModels) {
    loop {
        match event(inbox).await {
            Event::MachineReadsFinished {
                registry_read: true,
            } => return,
            Event::SubmitFailed(error) => panic!("unexpected submit failure: {error:?}"),
            Event::RequestFailed(error) => panic!("unexpected read failure: {error:?}"),
            Event::StoreRejected | Event::PersistenceUnavailable => {
                panic!("unexpected store or persistence failure");
            }
            Event::HistoryReady(..) | Event::Address(_) | Event::Store(_) => {
                panic!("automatic project, execution or address selection");
            }
            update => ui.accept(update),
        }
    }
}

#[tokio::test]
async fn local_bootstrap_delivers_incremental_rows_without_selecting_and_closes_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("service.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    // Open by fd like the real Linux connector, so a long test TMPDIR is valid.
    let parent = fs::File::open(dir.path()).unwrap();
    let listener =
        UnixListener::bind(format!("/proc/self/fd/{}/service.sock", parent.as_raw_fd())).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let peer = fixture::Peer::new();
    let server = {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let peer = peer.clone();
                        peers.spawn(async move { peer.run(stream).await });
                    }
                    completed = peers.join_next(), if !peers.is_empty() => {
                        completed.unwrap().unwrap();
                    }
                }
            }
        })
    };

    let data = dir.path().join("data");
    let mut storage = FileStorage::new(data.join("state")).unwrap();
    storage
        .set(
            "native.tabs.v1",
            r#"{"tabs":[{"id":7,"href":"/remembered"}],"active":7}"#,
        )
        .unwrap();
    let (dispatch, mut inbox) = mpsc::unbounded_channel();
    let ui_thread = thread::current().id();
    let client = start_in(
        data.clone(),
        LocalConfig::socket_only(socket),
        move |event| {
            assert_ne!(thread::current().id(), ui_thread);
            dispatch.send(event).unwrap();
        },
    )
    .unwrap();
    let mut ui = WindowModels::default();
    let projects = Box::pin(ModelChangeListenerContainer::new(Notifications::default()));
    let machines = Box::pin(ModelChangeListenerContainer::new(Notifications::default()));
    ui.projects
        .model_tracker()
        .attach_peer(projects.as_ref().model_peer());
    ui.machines
        .model_tracker()
        .attach_peer(machines.as_ref().model_peer());

    refresh_finished(&mut inbox, &mut ui).await;
    assert!(
        matches!(ui.state, Some(StartupState::Connection(ref info)) if info.state == ConnectionState::Connected)
    );
    let machine = ui.machines.row_data(0).unwrap();
    assert_eq!(machine.name, "Fixture machine");
    assert_eq!(machine.facts.as_ref().unwrap().retention_days, Some(17));
    assert!(machine
        .capabilities
        .as_ref()
        .unwrap()
        .methods
        .contains("projects.list"));
    assert_eq!(ui.projects.row_count(), 2);
    let unchanged = ui.projects.row_data(0).unwrap();
    assert_eq!(unchanged.name, "Fixture project");
    assert_eq!(
        projects.0.borrow().as_slice(),
        [("insert", 0, 1), ("insert", 1, 1)]
    );
    assert!(data.join("drafts").is_dir() && data.join("prefs").is_dir());

    projects.0.borrow_mut().clear();
    machines.0.borrow_mut().clear();
    client.refresh().unwrap();
    refresh_finished(&mut inbox, &mut ui).await;
    assert!(projects.0.borrow().is_empty() && machines.0.borrow().is_empty());
    assert!(Arc::ptr_eq(&unchanged, &ui.projects.row_data(0).unwrap()));
    assert!(Arc::ptr_eq(&machine, &ui.machines.row_data(0).unwrap()));

    peer.change_projects();
    client.refresh().unwrap();
    refresh_finished(&mut inbox, &mut ui).await;
    let notices = projects.0.borrow();
    assert_eq!(notices.len(), 2);
    assert!(notices.contains(&("remove", 1, 1)) && notices.contains(&("update", 0, 1)));
    assert_eq!(ui.projects.row_count(), 1);
    assert_eq!(ui.projects.row_data(0).unwrap().name, "Changed");

    client.navigate(Route::Root).unwrap();
    assert!(matches!(event(&mut inbox).await, Event::Address(href) if href == "/"));
    client.back().unwrap();
    assert!(matches!(event(&mut inbox).await, Event::Address(href) if href == "/remembered"));
    client.forward().unwrap();
    assert!(matches!(event(&mut inbox).await, Event::Address(href) if href == "/"));
    assert!(storage
        .get("native.tabs.v1")
        .unwrap()
        .unwrap()
        .contains(r#""href":"/""#));

    let calls = peer.calls();
    let method = |name| {
        calls
            .iter()
            .filter(|request| request["method"] == name)
            .count()
    };
    assert_eq!(method("service.subscribe.code"), 1);
    assert_eq!(method("service.capabilities"), 1); // Core caches this read per connection.
    assert_eq!(method("projects.list"), 4); // Subscription resync plus three reads.
    assert_eq!(method("machine.call"), 3);
    assert_eq!(calls.len(), 9); // No board, sidebar, execution/history, or mutation.

    let project = ProjectKey {
        machine_id: machine.id.clone(),
        project_id: unchanged.id.clone(),
    };
    client.open_project(project.clone()).unwrap();
    let Event::Store(changes) = event(&mut inbox).await else {
        panic!("no board changes for the explicitly selected project");
    };
    let board = changes.board.unwrap();
    assert_eq!(board.project, project);
    assert!(!board.tasks.is_empty());

    let execution = ExecutionKey {
        task: TaskKey {
            project,
            task_id: "fixture-task".into(),
        },
        execution_id: "fixture-execution".into(),
    };
    client.follow_execution(execution.clone()).unwrap();
    let stream = loop {
        match event(&mut inbox).await {
            Event::HistoryReady(stream, ready) => {
                assert_eq!(ready, execution);
                break stream;
            }
            Event::Store(_) => {} // Scoped facts can arrive before history is ready.
            _ => panic!("unexpected event while opening Conversation"),
        }
    };
    client.next_history_frame(stream).unwrap();
    loop {
        let Event::Store(changes) = event(&mut inbox).await else {
            panic!("no changes from the explicitly requested history frame");
        };
        if changes.decisions_changed.as_ref() == Some(&execution) {
            break;
        }
    }
    client.stop_following(stream).unwrap();
    assert!(matches!(event(&mut inbox).await, Event::HistoryEnded(id, None) if id == stream));
    assert!(peer.calls().iter().any(|request| {
        request["method"] == "native.history.follow"
            && request["params"]["executionId"] == "fixture-execution"
    }));

    client.shutdown().unwrap();
    timeout(WAIT, peer.wait_for_close()).await.unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn opening_completed_conversation_renders_the_scoped_result_and_worker() {
    open_conversation_with_worker(false, true).await;
}

#[tokio::test]
async fn opening_waiting_conversation_renders_workers_without_a_bound_result() {
    open_conversation_with_worker(true, true).await;
}

/// The seeded question's shape: the roster lists a finished worker, but no dispatch
/// was recorded. The capsule still counts it; the feed shows no worker row.
#[tokio::test]
async fn opening_waiting_conversation_without_a_recorded_dispatch_shows_no_worker_row() {
    open_conversation_with_worker(true, false).await;
}

#[tokio::test]
async fn opening_completed_conversation_without_a_recorded_dispatch_shows_no_worker_row() {
    open_conversation_with_worker(false, false).await;
}

/// The ordinary task route reads the seed-shaped socket replies and renders them,
/// without capture mode or an injected StoreChanges overlay/session. `dispatched`
/// adds the history row that records the worker's attempt; without it the worker is
/// only on the roster.
async fn open_conversation_with_worker(waiting: bool, dispatched: bool) {
    use crate::shell::{Shell, ShellOptions, ShellStorage};
    use workspace_slint_ui::ConvItemKind;

    i_slint_backend_testing::init_no_event_loop();
    let peer = if dispatched {
        fixture::Peer::conversation_dispatched(waiting)
    } else {
        fixture::Peer::conversation(waiting)
    };
    let (_dir, client, mut inbox, server) = serve(&peer);
    let client = std::rc::Rc::new(client);
    let shell = Shell::new(
        ShellOptions {
            size: Some((1280., 800.)),
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    let board = client.clone();
    shell.on_board_wanted(move |key| board.open_project(key.clone()).is_ok());
    let follow = client.clone();
    shell.on_follow_wanted(move |key| follow.follow_execution(key.clone()).is_ok());
    let frame = client.clone();
    shell.on_history_frame(move |stream| frame.next_history_frame(stream).is_ok());
    shell.open_href("/m/local/t/fixture-task");
    timeout(WAIT, async {
        loop {
            let update = inbox.recv().await.unwrap();
            match &update {
                Event::RequestFailed(error) => panic!("Conversation read failed: {error:?}"),
                Event::SubmitFailed(error) => panic!("Conversation read not submitted: {error:?}"),
                Event::StoreRejected => panic!("Conversation store rejected a read reply"),
                _ => {}
            }
            shell.accept(&update);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
            let view = shell.window().get_conversation();
            let expected_card = if waiting {
                view.question.present
            } else {
                view.result.present
            };
            let items: Vec<_> = shell.window().get_conversation_items().iter().collect();
            let message = items.iter().any(|item| {
                item.kind == ConvItemKind::Coordinator && item.text == "The specimen is ready."
            });
            let workers: Vec<_> = items
                .iter()
                .filter(|item| item.kind == ConvItemKind::Worker)
                .map(|item| {
                    (
                        item.key.to_string(),
                        item.text.to_string(),
                        item.status_label.to_string(),
                    )
                })
                .collect();
            if expected_card && view.team.present && message && (workers.len() == 1) == dispatched {
                assert_eq!(view.result.present, !waiting);
                assert!(!view.result.previous);
                // The capsule reads the roster either way.
                assert_eq!(view.team.count, "1 finished");
                if dispatched {
                    // The recorded attempt, after the message it followed, with the
                    // roster's face of the worker on that attempt; never the older
                    // execution's worker.
                    assert_eq!(
                        workers,
                        [(
                            "a:fixture-attempt".to_string(),
                            "General".to_string(),
                            "Finished".to_string()
                        )]
                    );
                    let at = |kind| items.iter().position(|item| item.kind == kind);
                    assert!(at(ConvItemKind::Coordinator) < at(ConvItemKind::Worker));
                } else {
                    assert!(workers.is_empty());
                }
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        let view = shell.window().get_conversation();
        let calls: Vec<_> = peer
            .calls()
            .iter()
            .map(|call| (call["method"].clone(), call["params"]["op"].clone()))
            .collect();
        panic!(
            "Conversation {} ({:?}, {:?}): result {}, team {}. Service calls: {calls:?}",
            shell.href(),
            shell.window().get_page(),
            view.state,
            view.result.present,
            view.team.count
        );
    });
    let facts_calls: Vec<_> = peer
        .calls()
        .into_iter()
        .filter(|call| call["params"]["op"] == "product.facts")
        .collect();
    assert_eq!(facts_calls.len(), 1);
    assert_eq!(
        facts_calls[0]["params"]["params"]["taskIds"],
        serde_json::json!(["fixture-task"])
    );

    drop(shell);
    stop(std::rc::Rc::try_unwrap(client).ok().unwrap(), &peer, server).await;
}

/// The shell's UI-thread index follows the real bootstrap's events: the machine, the
/// project list and a board read through the same row changes the producer applied.
#[tokio::test]
async fn the_shell_client_index_mirrors_the_real_bootstrap_rows() {
    use crate::shell::client::ClientIndex;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("service.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let parent = fs::File::open(dir.path()).unwrap();
    let listener =
        UnixListener::bind(format!("/proc/self/fd/{}/service.sock", parent.as_raw_fd())).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let peer = fixture::Peer::new();
    let server = {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let peer = peer.clone();
                        peers.spawn(async move { peer.run(stream).await });
                    }
                    completed = peers.join_next(), if !peers.is_empty() => {
                        completed.unwrap().unwrap();
                    }
                }
            }
        })
    };
    peer.refuse_projects(true);
    let (dispatch, mut inbox) = mpsc::unbounded_channel();
    let client = start_in(
        dir.path().join("data"),
        LocalConfig::socket_only(socket),
        move |event| dispatch.send(event).unwrap(),
    )
    .unwrap();
    let mut index = ClientIndex::new("local", None);
    loop {
        let event = event(&mut inbox).await;
        let finished = matches!(event, Event::MachineReadsFinished { .. });
        index.accept(&event);
        if finished {
            break;
        }
    }
    assert!(index.connected());
    assert!(index.has_read_issue());
    assert!(
        !index.loaded(),
        "a refused registry is not a successful empty read"
    );
    peer.refuse_projects(false);
    client.refresh().unwrap();
    loop {
        let event = event(&mut inbox).await;
        let finished = matches!(event, Event::MachineReadsFinished { .. });
        index.accept(&event);
        if finished {
            break;
        }
    }
    assert!(index.connected() && index.loaded());
    assert_eq!(index.project_count(), 2);
    assert!(!index.settled(), "no board was read yet");
    let wanted = index.take_wanted_boards();
    assert_eq!(wanted.len(), 2, "the shell asks for every board");
    // The first board is populated and the other registered board is empty.
    let first = wanted
        .iter()
        .find(|key| key.project_id.as_str() == "fixture-project")
        .unwrap()
        .clone();
    let empty = wanted.into_iter().find(|key| key != &first).unwrap();
    client.open_project(first.clone()).unwrap();
    let first_board = event(&mut inbox).await;
    let Event::Store(changes) = &first_board else {
        panic!("no board changes for the requested project");
    };
    let sent: Vec<String> = changes
        .board
        .as_ref()
        .unwrap()
        .tasks
        .operations()
        .iter()
        .filter_map(|op| match op {
            workspace_client_core::diff::RowOp::Insert { key, .. } => Some(key.to_string()),
            _ => None,
        })
        .collect();
    assert!(!sent.is_empty());
    index.accept(&first_board);
    assert!(!index.out_of_step());
    let summary = index
        .projects()
        .into_iter()
        .find(|summary| summary.project.id == first.project_id)
        .unwrap();
    assert!(
        !summary.views.is_empty(),
        "the board's tasks reach the index"
    );
    assert!(
        summary
            .views
            .iter()
            .all(|view| sent.contains(&view.key.task_id.to_string())),
        "every mirrored task is one the producer sent"
    );
    assert!(index.task(summary.views[0].key.task_id.as_str()).is_some());
    assert!(!index.has_read_issue());
    assert!(
        !index.settled(),
        "the populated board does not complete the empty board"
    );
    client.open_project(empty.clone()).unwrap();
    let update = event(&mut inbox).await;
    assert!(matches!(&update, Event::Store(changes)
        if changes.board.as_ref().is_some_and(|board| board.project == empty)
            && !changes.rows_changed() && changes.effects.is_empty()));
    index.accept(&update);
    assert!(index.settled(), "the empty board completes its first read");

    peer.disconnect();
    loop {
        let update = event(&mut inbox).await;
        index.accept(&update);
        if matches!(
            update,
            Event::MachineReadsFinished {
                registry_read: true
            }
        ) {
            break;
        }
    }
    assert!(index.connected());
    assert_eq!(
        peer.calls()
            .iter()
            .filter(|call| call["method"] == "service.subscribe.code")
            .count(),
        2,
        "the transport established a new subscription"
    );
    assert!(!index.settled(), "cached rows are not new board reads");
    let wanted = index.take_wanted_boards();
    assert_eq!(wanted.len(), 2);
    for project in wanted {
        client.open_project(project.clone()).unwrap();
        let update = event(&mut inbox).await;
        assert!(matches!(&update, Event::Store(changes)
            if changes.board.as_ref().is_some_and(|board| board.project == project)
                && !changes.rows_changed() && changes.effects.is_empty()));
        index.accept(&update);
    }
    assert!(
        index.settled(),
        "identical boards complete the reconnect reads"
    );
    assert!(index.task(summary.views[0].key.task_id.as_str()).is_some());
    client.shutdown().unwrap();
    timeout(WAIT, peer.wait_for_close()).await.unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn the_sidebar_settles_after_transport_board_admission_saturation() {
    use crate::shell::client::ClientIndex;

    const CAPACITY: usize = 48;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("service.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let parent = fs::File::open(dir.path()).unwrap();
    let listener =
        UnixListener::bind(format!("/proc/self/fd/{}/service.sock", parent.as_raw_fd())).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let mut peer = fixture::Peer::new();
    let release = peer.hold_boards(CAPACITY + 1);
    let server = {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let peer = peer.clone();
                        peers.spawn(async move { peer.run(stream).await });
                    }
                    completed = peers.join_next(), if !peers.is_empty() => {
                        completed.unwrap().unwrap();
                    }
                }
            }
        })
    };
    let (dispatch, mut inbox) = mpsc::unbounded_channel();
    let client = start_in(
        dir.path().join("data"),
        LocalConfig::socket_only(socket),
        move |event| dispatch.send(event).unwrap(),
    )
    .unwrap();
    let mut index = ClientIndex::new("local", None);
    loop {
        let update = event(&mut inbox).await;
        index.accept(&update);
        if matches!(
            update,
            Event::MachineReadsFinished {
                registry_read: true
            }
        ) {
            break;
        }
    }
    let wanted = index.take_wanted_boards();
    assert_eq!(wanted.len(), CAPACITY + 1);
    let (last, admitted) = wanted.split_last().unwrap();
    for (n, key) in admitted.iter().enumerate() {
        client.open_project(key.clone()).unwrap();
        timeout(WAIT, peer.wait_for_boards(n + 1)).await.unwrap();
    }
    assert!(!index.settled());
    client.open_project(last.clone()).unwrap();
    assert!(
        timeout(
            Duration::from_millis(200),
            peer.wait_for_boards(CAPACITY + 1)
        )
        .await
        .is_err(),
        "the extra board cannot reach the peer while all replies are held"
    );
    let mut completed = std::collections::BTreeSet::new();
    release.add_permits(1);
    tokio::select! {
        result = timeout(WAIT, peer.wait_for_boards(CAPACITY + 1)) => result.unwrap(),
        update = async {
            loop {
                let update = event(&mut inbox).await;
                let Event::Store(changes) = &update else {
                    break update;
                };
                assert!(completed.insert(changes.board.as_ref().unwrap().project.clone()));
                index.accept(&update);
            }
        } => match update {
            Event::SubmitFailed(error) => panic!("queued board was dropped: {error:?}"),
            _ => panic!("unexpected event while waiting for board admission"),
        }
    }
    assert!(!index.settled());
    release.add_permits(CAPACITY);
    while !index.settled() {
        let update = event(&mut inbox).await;
        let Event::Store(changes) = &update else {
            panic!("expected a board read completion");
        };
        let key = changes.board.as_ref().unwrap().project.clone();
        assert!(completed.insert(key), "duplicate board completion");
        index.accept(&update);
    }
    assert_eq!(completed.len(), CAPACITY + 1);
    assert!(completed.contains(last) && completed.contains(&admitted[CAPACITY - 1]));
    assert!(!index.has_read_issue() && !index.out_of_step());
    assert_eq!(
        peer.calls()
            .iter()
            .filter(|call| call["method"] == "native.board.snapshot")
            .count(),
        CAPACITY + 1
    );
    client.shutdown().unwrap();
    timeout(WAIT, peer.wait_for_close()).await.unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn missing_local_socket_reports_disconnected_and_joins() {
    let dir = tempfile::tempdir().unwrap();
    let (send, mut inbox) = mpsc::unbounded_channel();
    let mut config = LocalConfig::socket_only(dir.path().join("missing.sock"));
    config.runtime.startup_grace = Duration::ZERO;
    let client = start_in(dir.path().join("data"), config, move |event| {
        send.send(event).unwrap();
    })
    .unwrap();
    let mut index = crate::shell::client::ClientIndex::new("local", None);
    loop {
        let update = event(&mut inbox).await;
        let offline = matches!(&update, Event::State(StartupState::Connection(info))
            if info.state == ConnectionState::Disconnected || info.state == ConnectionState::Unavailable);
        index.accept(&update);
        if offline {
            break;
        }
    }
    assert!(index.unreachable());
    client.refresh().unwrap();
    loop {
        let update = event(&mut inbox).await;
        let failed = matches!(
            &update,
            Event::RequestFailed(workspace_client_core::client::ClientError::Disconnected)
        );
        index.accept(&update);
        if failed {
            break;
        }
    }
    assert!(index.unreachable());
    assert_eq!(index.read_issue(), None);
    client.shutdown().unwrap();
    while inbox.try_recv().is_ok() {}
    assert!(matches!(
        inbox.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

/// Serves `peer` on a private socket and starts the real bootstrap against it.
fn serve(
    peer: &fixture::Peer,
) -> (
    tempfile::TempDir,
    Bootstrap,
    mpsc::UnboundedReceiver<Event>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("service.sock");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let parent = fs::File::open(dir.path()).unwrap();
    let listener =
        UnixListener::bind(format!("/proc/self/fd/{}/service.sock", parent.as_raw_fd())).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let server = {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let peer = peer.clone();
                        peers.spawn(async move { peer.run(stream).await });
                    }
                    completed = peers.join_next(), if !peers.is_empty() => {
                        completed.unwrap().unwrap();
                    }
                }
            }
        })
    };
    let (dispatch, inbox) = mpsc::unbounded_channel();
    let client = start_in(
        dir.path().join("data"),
        LocalConfig::socket_only(socket),
        move |event| dispatch.send(event).unwrap(),
    )
    .unwrap();
    (dir, client, inbox, server)
}

/// Applies bootstrap events to the shell's index until one satisfies `done`.
async fn until(
    inbox: &mut mpsc::UnboundedReceiver<Event>,
    index: &mut crate::shell::client::ClientIndex,
    done: impl Fn(&Event) -> bool,
) {
    loop {
        let update = event(inbox).await;
        index.accept(&update);
        if done(&update) {
            return;
        }
    }
}

fn settings_reads(peer: &fixture::Peer) -> usize {
    peer.calls()
        .iter()
        .filter(|call| call["method"] == "machine.call" && call["params"]["op"] == "config.read")
        .count()
}

async fn stop(client: Bootstrap, peer: &fixture::Peer, server: tokio::task::JoinHandle<()>) {
    client.shutdown().unwrap();
    timeout(WAIT, peer.wait_for_close()).await.unwrap();
    server.abort();
    let _ = server.await;
}

/// The settings read through the real bootstrap: a read asked while one is out reaches
/// the service once, the answer is shown, and a new connection drops the values read on
/// the old one and reads them again.
#[tokio::test]
async fn settings_are_read_once_per_connection_and_again_after_a_reconnect() {
    use crate::shell::client::{ClientIndex, SettingsRead};
    let mut peer = fixture::Peer::new();
    let gate = peer.hold_settings();
    let (_dir, client, mut inbox, server) = serve(&peer);
    let mut index = ClientIndex::new("local", None);
    let finished = |e: &Event| {
        matches!(
            e,
            Event::MachineReadsFinished {
                registry_read: true
            }
        )
    };
    until(&mut inbox, &mut index, finished).await;

    assert!(index.want_settings());
    client.read_settings().unwrap();
    client.read_settings().unwrap();
    timeout(WAIT, async {
        while settings_reads(&peer) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        settings_reads(&peer),
        1,
        "a read already out is not asked again"
    );
    assert!(
        !index.want_settings(),
        "the shell does not ask twice either"
    );
    assert_eq!(index.settings(), &SettingsRead::Reading);
    gate.add_permits(1);
    until(&mut inbox, &mut index, |e| matches!(e, Event::Settings(_))).await;
    let SettingsRead::Read(first) = index.settings().clone() else {
        panic!("the answer is shown: {:?}", index.settings());
    };
    assert!(!index.want_settings(), "read once on this connection");

    peer.disconnect();
    until(&mut inbox, &mut index, |e| {
        matches!(
            e,
            Event::MachineReadsStarted {
                new_connection: true
            }
        )
    })
    .await;
    assert_eq!(
        index.settings(),
        &SettingsRead::NotRead,
        "values read on the old connection are not shown as current"
    );
    until(&mut inbox, &mut index, finished).await;
    assert!(index.want_settings(), "the new connection reads them again");
    client.read_settings().unwrap();
    gate.add_permits(1);
    until(&mut inbox, &mut index, |e| matches!(e, Event::Settings(_))).await;
    assert!(matches!(index.settings(), SettingsRead::Read(value) if *value == first));
    assert_eq!(settings_reads(&peer), 2);
    stop(client, &peer, server).await;
}

/// A settings read the transport cannot take now (every request slot holds a board read)
/// fails with the transport's reason instead of loading forever; Try again reads it.
#[tokio::test]
async fn a_settings_read_the_transport_cannot_take_fails_and_is_tried_again() {
    use crate::shell::client::{ClientIndex, SettingsRead};
    const CAPACITY: usize = 48;
    let mut peer = fixture::Peer::new();
    let release = peer.hold_boards(CAPACITY);
    let (_dir, client, mut inbox, server) = serve(&peer);
    let mut index = ClientIndex::new("local", None);
    until(&mut inbox, &mut index, |e| {
        matches!(
            e,
            Event::MachineReadsFinished {
                registry_read: true
            }
        )
    })
    .await;
    let wanted = index.take_wanted_boards();
    assert_eq!(wanted.len(), CAPACITY);
    for (n, key) in wanted.iter().enumerate() {
        client.open_project(key.clone()).unwrap();
        timeout(WAIT, peer.wait_for_boards(n + 1)).await.unwrap();
    }

    assert!(index.want_settings());
    client.read_settings().unwrap();
    until(&mut inbox, &mut index, |e| matches!(e, Event::Settings(_))).await;
    match index.settings() {
        SettingsRead::Failed(reason) => assert!(reason.contains("busy"), "{reason}"),
        other => panic!("the read failed with a reason, not {other:?}"),
    }
    assert!(!index.want_settings(), "a failed read waits for Try again");
    assert_eq!(
        settings_reads(&peer),
        0,
        "the read never reached the service"
    );

    release.add_permits(CAPACITY);
    for _ in 0..CAPACITY {
        let update = event(&mut inbox).await;
        assert!(matches!(&update, Event::Store(changes) if changes.board.is_some()));
        index.accept(&update);
    }
    assert!(index.retry_settings());
    assert!(index.want_settings());
    client.read_settings().unwrap();
    until(&mut inbox, &mut index, |e| matches!(e, Event::Settings(_))).await;
    assert!(
        matches!(index.settings(), SettingsRead::Read(_)),
        "{:?}",
        index.settings()
    );
    assert_eq!(settings_reads(&peer), 1);
    stop(client, &peer, server).await;
}

/// A quick A then B follow through the real bootstrap and transport: whatever A's stream
/// does meanwhile (ready, then ended by B's), B's stream is the one followed and B's first
/// page is read; no frame of A is pulled.
#[tokio::test]
async fn a_quick_follow_switch_reads_the_second_executions_first_page() {
    use crate::shell::client::ClientIndex;
    let peer = fixture::Peer::new();
    let (_dir, client, mut inbox, server) = serve(&peer);
    let mut index = ClientIndex::new("local", None);
    until(&mut inbox, &mut index, |e| {
        matches!(
            e,
            Event::MachineReadsFinished {
                registry_read: true
            }
        )
    })
    .await;
    let project = ProjectKey {
        machine_id: "local".into(),
        project_id: "fixture-project".into(),
    };
    // The board names the task's current execution: a history page counts only for it.
    client.open_project(project.clone()).unwrap();
    until(&mut inbox, &mut index, |e| {
        matches!(e, Event::Store(changes) if changes.board.as_ref().is_some_and(|b| b.project == project))
    })
    .await;
    let execution = |id: &str| ExecutionKey {
        task: TaskKey {
            project: project.clone(),
            task_id: "fixture-task".into(),
        },
        execution_id: id.into(),
    };
    let (a, b) = (
        execution("earlier-execution"),
        execution("fixture-execution"),
    );
    assert!(index.want_follow(&a));
    client.follow_execution(a.clone()).unwrap();
    assert!(index.want_follow(&b));
    client.follow_execution(b.clone()).unwrap();
    let mut ready = Vec::new();
    while !index.conversation(&b).is_some_and(|c| c.read) {
        let update = event(&mut inbox).await;
        if let Event::HistoryReady(_, execution) = &update {
            ready.push(execution.clone());
        }
        index.accept(&update);
        if let Some(stream) = index.take_frame_pull() {
            client.next_history_frame(stream).unwrap();
        }
    }
    assert_eq!(ready.last(), Some(&b), "B's stream is ready last");
    assert_eq!(index.following(), Some(&b));
    assert!(
        index.conversation(&a).is_none(),
        "nothing of A is shown for B"
    );
    let pulled: Vec<_> = peer
        .calls()
        .iter()
        .filter(|call| call["method"] == "native.history.follow")
        .map(|call| call["params"]["executionId"].clone())
        .collect();
    assert_eq!(pulled, ["fixture-execution"], "only B's frame is pulled");
    stop(client, &peer, server).await;
}

#[test]
fn model_move_uses_remove_and_insert_and_preserves_the_row() {
    let mut rows = KeyedRows::default();
    let model = VecModel::default();
    apply(
        &model,
        &rows.reconcile([("a", "alpha"), ("b", "beta")]).unwrap(),
    );
    let saved = model.row_data(1).unwrap();
    let peer = Box::pin(ModelChangeListenerContainer::new(Notifications::default()));
    model
        .model_tracker()
        .attach_peer(peer.as_ref().model_peer());
    apply(
        &model,
        &rows.reconcile([("b", "beta"), ("a", "alpha")]).unwrap(),
    );
    assert!(Arc::ptr_eq(&saved, &model.row_data(0).unwrap()));
    assert_eq!(
        peer.0.borrow().as_slice(),
        [("remove", 1, 1), ("insert", 0, 1)]
    );
}

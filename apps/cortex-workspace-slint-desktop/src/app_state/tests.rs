use super::*;
use crate::row_model::{apply, WindowModels};
use slint::{
    private_unstable_api::re_exports::{ModelChangeListener, ModelChangeListenerContainer},
    Model, VecModel,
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
            Event::MachineReadsFinished => return,
            Event::SubmitFailed(error) => panic!("unexpected submit failure: {error:?}"),
            Event::RequestFailed(error) => panic!("unexpected read failure: {error:?}"),
            Event::StoreRejected | Event::PersistenceUnavailable => {
                panic!("unexpected store or persistence failure");
            }
            Event::HistoryReady(_) | Event::Address(_) | Event::Store(_) => {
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
    let Event::HistoryReady(stream) = event(&mut inbox).await else {
        panic!("no ready history stream for the explicitly selected execution");
    };
    client.next_history_frame(stream).unwrap();
    let Event::Store(changes) = event(&mut inbox).await else {
        panic!("no changes from the explicitly requested history frame");
    };
    assert_eq!(changes.decisions_changed, Some(execution));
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
async fn missing_local_socket_reports_disconnected_and_joins() {
    let dir = tempfile::tempdir().unwrap();
    let (send, mut inbox) = mpsc::unbounded_channel();
    let mut config = LocalConfig::socket_only(dir.path().join("missing.sock"));
    config.runtime.startup_grace = Duration::ZERO;
    let client = start_in(dir.path().join("data"), config, move |event| {
        send.send(event).unwrap();
    })
    .unwrap();
    loop {
        if matches!(event(&mut inbox).await, Event::State(StartupState::Connection(info))
            if info.state == ConnectionState::Disconnected || info.state == ConnectionState::Unavailable)
        {
            break;
        }
    }
    client.shutdown().unwrap();
    while inbox.try_recv().is_ok() {}
    assert!(matches!(
        inbox.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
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

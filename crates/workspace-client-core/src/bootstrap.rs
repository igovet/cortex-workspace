//! Selection-free startup shared by the native shells.
//!
//! The shell owns the handle and the event-loop dispatch. This module owns the
//! background store, persisted data, and the lifetime of one transport session.

pub use crate::client::ReportContent;
use crate::client::ReportRead;
use crate::{
    client::{
        ClientError, ClientEvent, ClientInbox, ClientReply, ClientRequest, RequestId, SubmitError,
        SubscriptionId, WorkspaceClient,
    },
    diff::{ChangeSet, RowOp},
    model::{
        ConnectionInfo, ConnectionState, ExecutionKey, Machine, MachineId, MachineKind, Project,
        ProjectKey, ReadIdentity, ReadScope, StoreInput, TaskKey, WorkerStatus,
    },
    nav::{
        router::{href_of, Route},
        tabs::{TabList, FRESH_HREF},
    },
    persist::{
        local_drafts::LocalDrafts,
        prefs::Preferences,
        storage::{FileStorage, Storage},
    },
    store::{
        selectors::decision_open,
        unseen::{LegacySeen, UnseenState},
        StoreChanges, StoreEffect, WorkspaceStore, PUSH_GAP_MS,
    },
    transport::RuntimeClient,
};
use std::{
    collections::{HashSet, VecDeque},
    io,
    path::PathBuf,
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use workspace_protocol::read::HistoryFollowRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupState {
    Unpaired,
    PairingSelectionRequired,
    Unavailable,
    Connection(ConnectionInfo),
}

/// Delivered from one producer in order. A shell must enqueue, not wait for
/// its UI thread (the UI thread joins the producer at shutdown).
pub enum Event {
    State(StartupState),
    Machines(ChangeSet<MachineId, Machine>),
    Projects(ChangeSet<ProjectKey, Project>),
    Store(Box<StoreChanges>),
    MachineReadsStarted {
        new_connection: bool,
    },
    /// The batch drained; only an accepted project registry confirms whether it is empty.
    MachineReadsFinished {
        registry_read: bool,
    },
    /// The stream of the latest [`Bootstrap::follow_execution`] is ready, for that
    /// execution. A follow replaced before its stream was ready is not reported; the
    /// transport keeps one stream and ends a replaced one with `HistoryEnded`.
    HistoryReady(SubscriptionId, ExecutionKey),
    HistoryEnded(SubscriptionId, Option<ClientError>),
    /// The transport did not admit the follow of this execution (its request queue was
    /// full or closed): no stream opens for it, and the shell may ask again.
    FollowNotAdmitted(ExecutionKey, SubmitError),
    /// The transport did not admit the next frame of this stream; it stays open and
    /// the shell may pull again.
    FrameNotAdmitted(SubscriptionId, SubmitError),
    /// The answer to [`Bootstrap::read_settings`]: the machine's settings read model
    /// (`config.read`), or why it was not read. A failure here is the settings page's
    /// own and is not also reported as `RequestFailed`.
    Settings(Result<serde_json::Value, ClientError>),
    PlanPage {
        reader_request: u64,
        execution: ExecutionKey,
        cursor: Option<u64>,
        result: Result<crate::model::TaskPlan, ClientError>,
    },
    ReportPage {
        reader_request: u64,
        execution: ExecutionKey,
        report_id: String,
        cursor: Option<String>,
        result: Result<ReportContent, ClientError>,
    },
    RequestFailed(ClientError),
    SubmitFailed(SubmitError),
    StoreRejected,
    PersistenceUnavailable,
    Address(String),
}

impl ReportRead {
    fn finish(self, result: Result<ReportContent, ClientError>) -> Event {
        Event::ReportPage {
            reader_request: self.reader_request,
            execution: self.execution,
            report_id: self.report_id,
            cursor: self.cursor,
            result,
        }
    }
}

enum Command {
    Refresh,
    ReadSettings,
    Read(ClientRequest),
    Unsubscribe(SubscriptionId),
    Visit(Route),
    Step(isize),
}

struct Session {
    machine: MachineId,
    name: String,
    kind: MachineKind,
    client: RuntimeClient,
    inbox: ClientInbox,
}

pub struct Bootstrap {
    commands: mpsc::Sender<Command>,
    stop: watch::Sender<bool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Bootstrap {
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub fn local(
        data_dir: PathBuf,
        config: crate::transport::LocalConfig,
        dispatch: impl FnMut(Event) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start(data_dir, dispatch, |_| {
            let machine = MachineId::from("local");
            let (client, inbox) = config
                .start(machine.clone())
                .map_err(|_| StartupState::Unavailable)?;
            Ok(Session {
                machine,
                name: "This computer".into(),
                kind: MachineKind::Local,
                client,
                inbox,
            })
        })
    }

    #[cfg(all(unix, feature = "remote"))]
    pub fn paired(
        config: crate::transport::RemoteConfig,
        dispatch: impl FnMut(Event) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start(config.state_dir.clone(), dispatch, |data| {
            let pairs = config
                .saved_pairs()
                .map_err(|_| StartupState::Unavailable)?;
            let saved = data._prefs.get("cw.ws.machine");
            let (machine, name) = choose_pair(&pairs, saved.as_str())?.clone();
            let remote = config
                .start(machine.clone())
                .map_err(|_| StartupState::Unavailable)?;
            Ok(Session {
                machine,
                name,
                kind: MachineKind::Remote,
                client: remote.client,
                inbox: remote.inbox,
            })
        })
    }

    fn start(
        data_dir: PathBuf,
        mut dispatch: impl FnMut(Event) + Send + 'static,
        open: impl FnOnce(&ClientData) -> Result<Session, StartupState> + Send + 'static,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, receive) = mpsc::channel(16);
        let (stop, stopped) = watch::channel(false);
        let worker = thread::Builder::new()
            .name("workspace-app-state".into())
            .spawn(move || {
                let Ok(mut data) = ClientData::open(data_dir) else {
                    dispatch(Event::State(StartupState::Unavailable));
                    dispatch(Event::PersistenceUnavailable);
                    return;
                };
                let session = match open(&data) {
                    Ok(session) => session,
                    Err(state) => {
                        dispatch(Event::State(state));
                        return;
                    }
                };
                if data.load_unseen(&session.machine).is_err() {
                    dispatch(Event::PersistenceUnavailable);
                }
                runtime.block_on(run(session, data, receive, stopped, dispatch));
            })?;
        Ok(Self {
            commands,
            stop,
            worker: Some(worker),
        })
    }

    fn send(&self, command: Command) -> Result<(), SubmitError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SubmitError::Full,
                mpsc::error::TrySendError::Closed(_) => SubmitError::Closed,
            })
    }

    pub fn refresh(&self) -> Result<(), SubmitError> {
        self.send(Command::Refresh)
    }

    pub fn open_project(&self, project: ProjectKey) -> Result<(), SubmitError> {
        self.send(Command::Read(ClientRequest::Board { project }))
    }

    /// Reads the connected machine's settings once; the answer arrives as
    /// [`Event::Settings`], also when the transport cannot take the read now. A read
    /// already out is not asked again.
    pub fn read_settings(&self) -> Result<(), SubmitError> {
        self.send(Command::ReadSettings)
    }

    pub fn read_report(
        &self,
        reader_request: u64,
        execution: &ExecutionKey,
        report_id: &str,
        cursor: Option<&str>,
    ) -> Result<(), SubmitError> {
        self.send(Command::Read(ClientRequest::ReportPage(ReportRead {
            reader_request,
            execution: execution.clone(),
            report_id: report_id.into(),
            cursor: cursor.map(str::to_owned),
        })))
    }

    /// Open Conversation for the current execution: hydrate its settled result and
    /// workers alongside the history stream, which the desktop pulls one frame at a time.
    pub fn follow_execution(&self, execution: ExecutionKey) -> Result<(), SubmitError> {
        let request = HistoryFollowRequest {
            project_id: execution.task.project.project_id.to_string(),
            task_id: execution.task.task_id.to_string(),
            execution_id: execution.execution_id.to_string(),
            generation: None,
            cursor: None,
            limit: 100,
        };
        self.send(Command::Read(ClientRequest::FollowHistory {
            execution,
            request,
        }))
    }

    pub fn read_plan(
        &self,
        reader_request: u64,
        execution: ExecutionKey,
        cursor: Option<u64>,
    ) -> Result<(), SubmitError> {
        self.send(Command::Read(ClientRequest::PlanFacts {
            reader_request,
            execution,
            cursor,
        }))
    }

    pub fn next_history_frame(&self, subscription: SubscriptionId) -> Result<(), SubmitError> {
        self.send(Command::Read(ClientRequest::NextHistoryFrame {
            subscription,
        }))
    }

    pub fn stop_following(&self, subscription: SubscriptionId) -> Result<(), SubmitError> {
        self.send(Command::Unsubscribe(subscription))
    }

    /// Address changes are local. They never imply a project or execution read.
    pub fn navigate(&self, route: Route) -> Result<(), SubmitError> {
        self.send(Command::Visit(route))
    }

    pub fn back(&self) -> Result<(), SubmitError> {
        self.send(Command::Step(-1))
    }

    pub fn forward(&self) -> Result<(), SubmitError> {
        self.send(Command::Step(1))
    }

    pub fn shutdown(mut self) -> thread::Result<()> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> thread::Result<()> {
        self.stop.send_replace(true);
        self.worker.take().map_or(Ok(()), thread::JoinHandle::join)
    }
}

impl Drop for Bootstrap {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

#[cfg(all(unix, feature = "remote"))]
fn choose_pair<'a>(
    pairs: &'a [(MachineId, String)],
    saved: Option<&str>,
) -> Result<&'a (MachineId, String), StartupState> {
    match pairs {
        [] => Err(StartupState::Unpaired),
        [only] => Ok(only),
        _ => pairs
            .iter()
            .find(|(id, _)| Some(id.as_str()) == saved)
            .ok_or(StartupState::PairingSelectionRequired),
    }
}

struct ClientData {
    storage: FileStorage,
    _prefs: Preferences<FileStorage>,
    // Draft records are loaded by explicit keys, never enumerated at startup.
    _drafts: LocalDrafts<FileStorage>,
    tabs: TabList,
    unseen: UnseenState,
}

const TAB_KEY: &str = "native.tabs.v1";

impl ClientData {
    fn open(root: PathBuf) -> io::Result<Self> {
        let storage = FileStorage::new(root.join("state"))?;
        let stored = storage
            .get(TAB_KEY)?
            .and_then(|value| serde_json::from_str(&value).ok());
        Ok(Self {
            storage,
            _prefs: Preferences::new(FileStorage::new(root.join("prefs"))?),
            _drafts: LocalDrafts::new(FileStorage::new(root.join("drafts"))?),
            tabs: TabList::start(stored, FRESH_HREF),
            unseen: UnseenState::default(),
        })
    }

    fn load_unseen(&mut self, machine: &MachineId) -> io::Result<()> {
        if let Some(value) = self.storage.get(&format!("native.unseen.v1:{machine}"))? {
            self.unseen
                .set_legacy(machine.clone(), LegacySeen::decode(&value));
        }
        Ok(())
    }

    fn navigation(&mut self, command: Command, dispatch: &mut impl FnMut(Event)) {
        let tab = self.tabs.active;
        let before = self.tabs.encode();
        match command {
            Command::Visit(route) => self.tabs.visit(tab, href_of(&route), false),
            Command::Step(by) => self.tabs.step(tab, by),
            _ => unreachable!("not a navigation command"),
        }
        let after = self.tabs.encode();
        if after == before {
            return;
        }
        if self
            .storage
            .set(
                TAB_KEY,
                &serde_json::to_string(&after).expect("serializable tabs"),
            )
            .is_err()
        {
            dispatch(Event::PersistenceUnavailable);
        }
        if let Some(active) = after.tabs.into_iter().find(|row| row.id == tab) {
            dispatch(Event::Address(active.href));
        }
    }
}

async fn run(
    mut session: Session,
    mut data: ClientData,
    mut commands: mpsc::Receiver<Command>,
    mut stop: watch::Receiver<bool>,
    mut dispatch: impl FnMut(Event),
) {
    let mut store = WorkspaceStore::default();
    let mut generation = None;
    let mut connected = false;
    let mut pending = HashSet::new();
    let mut registry_read = false;
    // The settings read out now, so its answer goes to `Event::Settings`.
    let mut settings_read: Option<RequestId> = None;
    let mut plans = std::collections::HashMap::<RequestId, (u64, ExecutionKey, Option<u64>)>::new();
    let mut reports = std::collections::HashMap::<RequestId, ReportRead>::new();
    // The latest history follow submitted on this connection, its execution and the
    // stream it opened. Readiness of an earlier follow and frame pulls for any other
    // stream are stale: the transport keeps one stream and ends the one it replaces.
    let mut follow: Option<(RequestId, ExecutionKey, Option<SubscriptionId>)> = None;
    // History frames out now: a frame cancelled because its stream was replaced or
    // stopped is not a read failure (`HistoryEnded` reports the stream's end).
    let mut frames: HashSet<RequestId> = HashSet::new();
    // Keep at most one board outside the bounded command queue while the
    // transport is full. Continue draining replies and honour shutdown.
    let mut pending_board = None;
    // Transport subscriptions survive connection changes. Keep one for the
    // machine, independent of the currently displayed execution's history.
    let mut subscribed = false;
    let mut refresh = BoardRefresh::default();
    let mut tick = tokio::time::interval(Duration::from_millis(PUSH_GAP_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => break,
            _ = tick.tick(), if connected && refresh.needed() => {
                if refresh.registry && pending.is_empty() {
                    refresh.registry = false;
                    pending = read_machine(&session, false, &mut dispatch);
                }
                if pending_board.is_none() {
                    pending_board = refresh.next_board(&store);
                }
                let active = follow.as_ref().and_then(|(_, key, stream)| stream.map(|_| key));
                refresh.facts.submit_next(&session.client, &store, &mut dispatch, |key| {
                    Some(ClientRequest::SettledProjectFacts { scope: ReadScope::Execution(key.clone()) })
                });
                refresh.decisions.submit_next(&session.client, &store, &mut dispatch, |key| {
                    if active == Some(key) {
                        missing_decisions(&store, key)
                    } else {
                        Some(ClientRequest::Decisions { execution: key.clone(), expected_revision: None })
                    }
                });
            }
            event = session.inbox.recv() => match event {
                Some(ClientEvent::Connection { generation: next, info, .. }) => {
                    let machine = &session.machine;
                    let was_connected = connected && generation == Some(next);
                    connected = info.state == ConnectionState::Connected;
                    generation = Some(next);
                    dispatch(Event::State(StartupState::Connection(info.clone())));
                    if store.snapshot().machines.get(machine).is_none() {
                        let input = StoreInput::Machine {
                            read: ReadIdentity {
                                scope: ReadScope::Machine(machine.clone()), connection_generation: next,
                                order: 0, service_generation: None, version: None, high_watermark: None,
                            },
                            machine: Box::new(Machine {
                                id: machine.clone(), name: session.name.clone(), kind: session.kind,
                                connection: info, capabilities: None, facts: None,
                            }),
                        };
                        apply_input(&mut store, input, &mut refresh, &mut dispatch);
                    } else {
                        machine_rows(store.set_connection(machine, next, info), &mut dispatch);
                    }
                    if !connected || !was_connected {
                        pending.clear();
                        registry_read = false;
                        settings_read = None;
                        for (_, (reader_request, execution, cursor)) in plans.drain() {
                            dispatch(Event::PlanPage { reader_request, execution, cursor, result: Err(ClientError::Disconnected) });
                        }
                        for (_, page) in reports.drain() {
                            dispatch(page.finish(Err(ClientError::Disconnected)));
                        }
                        follow = None;
                        frames.clear();
                        refresh = BoardRefresh::default();
                        pending_board = None;
                    }
                    if connected && !was_connected {
                        pending = read_machine(&session, true, &mut dispatch);
                    }
                }
                Some(ClientEvent::Reply { request, read, result }) if settings_read == Some(request) => {
                    settings_read = None;
                    if generation == Some(read.connection_generation) {
                        dispatch(Event::Settings(match result {
                            Ok(ClientReply::MachineSettings(value)) => Ok(value),
                            Ok(_) => Err(ClientError::InvalidMessage),
                            Err(error) => Err(error),
                        }));
                    }
                }
                Some(ClientEvent::Reply { request, read, result }) if generation == Some(read.connection_generation) => {
                    if let Some((reader_request, execution, cursor)) = plans.remove(&request) {
                        let result = match result {
                            Ok(ClientReply::PlanPage(page)) => Ok(page),
                            Ok(_) => Err(ClientError::InvalidMessage),
                            Err(error) => Err(error),
                        };
                        dispatch(Event::PlanPage { reader_request, execution, cursor, result });
                        continue;
                    }
                    if let Some(page) = reports.remove(&request) {
                        dispatch(page.finish(match result {
                            Ok(ClientReply::ReportPage(content)) => Ok(content),
                            Ok(_) => Err(ClientError::InvalidMessage),
                            Err(error) => Err(error),
                        }));
                        continue;
                    }
                    let frame = frames.remove(&request);
                    if !frame {
                        if let ReadScope::Project(project) = &read.scope {
                            refresh.reading.remove(project);
                        }
                    }
                    if refresh.facts.pending == Some(request) {
                        refresh.facts.pending = None;
                    }
                    if refresh.decisions.pending == Some(request) {
                        refresh.decisions.pending = None;
                    }
                    let latest_follow = follow.as_ref().is_some_and(|(id, _, _)| *id == request);
                    match result {
                        Ok(ClientReply::Projects(rows)) => match store.apply_registry(&read, rows) {
                            Ok(changes) => {
                                if !subscribed {
                                    match session.client.try_submit(ClientRequest::Subscribe {
                                        scope: ReadScope::Machine(session.machine.clone()),
                                    }) {
                                        Ok(_) => subscribed = true,
                                        Err(error) => dispatch(Event::SubmitFailed(error)),
                                    }
                                }
                                registry_read |= pending.contains(&request);
                                if !changes.is_empty() {
                                    dispatch(Event::Projects(changes));
                                }
                            }
                            Err(_) => dispatch(Event::StoreRejected),
                        },
                        Ok(ClientReply::Capabilities(caps)) => match store.apply_capabilities(&read, caps) {
                            Ok(changes) => machine_rows(changes, &mut dispatch),
                            Err(_) => dispatch(Event::StoreRejected),
                        },
                        Ok(ClientReply::MachineOverview(overview)) => match store.apply_machine_overview(&read, overview) {
                            Ok(changes) => machine_rows(changes, &mut dispatch),
                            Err(_) => dispatch(Event::StoreRejected),
                        },
                        Ok(ClientReply::Store(input)) => apply_input(&mut store, *input, &mut refresh, &mut dispatch),
                        Ok(ClientReply::Subscribed(id)) => {
                            if let Some((_, execution, stream)) = follow.as_mut().filter(|_| latest_follow) {
                                *stream = Some(id);
                                dispatch(Event::HistoryReady(id, execution.clone()));
                            }
                        }
                        Ok(_) => {}
                        Err(ClientError::Cancelled) if frame => {}
                        Err(error) => dispatch(Event::RequestFailed(error)),
                    }
                    if pending.remove(&request) && pending.is_empty() {
                        dispatch(Event::MachineReadsFinished { registry_read: std::mem::take(&mut registry_read) });
                    }
                }
                Some(ClientEvent::Subscription { input, .. }) if connected => {
                    if let Some((_, execution, _)) = &follow {
                        let project = &execution.task.project;
                        let affected = match input.as_ref() {
                            StoreInput::Projection { read, .. } => read.scope == ReadScope::Project(project.clone()),
                            StoreInput::Invalidate { scope: ReadScope::Project(key), .. } => key == project,
                            StoreInput::Invalidate { scope: ReadScope::Machine(_), .. } => true,
                            _ => false,
                        };
                        if affected {
                            refresh.facts.queue(execution);
                        }
                    }
                    apply_input(&mut store, *input, &mut refresh, &mut dispatch);
                }
                Some(ClientEvent::SubscriptionEnded { subscription, error }) => {
                    if let Some((_, _, stream)) = follow.as_mut().filter(|(_, _, s)| *s == Some(subscription)) {
                        *stream = None;
                    }
                    dispatch(Event::HistoryEnded(subscription, error));
                }
                Some(_) => {}
                None => {
                    if connected {
                        dispatch(Event::State(StartupState::Unavailable));
                    }
                    break;
                }
            },
            result = async {
                session.client.submit_board_when_ready(pending_board.as_ref().unwrap()).await
            }, if pending_board.is_some() => {
                if result.is_ok() {
                    refresh.reading.insert(pending_board.take().expect("submitted board"));
                } else {
                    pending_board = None;
                    dispatch(Event::RequestFailed(ClientError::Unavailable {
                        reason: "Workspace client is no longer accepting requests".into(),
                    }));
                }
            },
            command = commands.recv(), if pending_board.is_none() => match command {
                Some(Command::Refresh) if connected && pending.is_empty() => pending = read_machine(&session, false, &mut dispatch),
                Some(Command::Refresh) if !connected => dispatch(Event::RequestFailed(ClientError::Disconnected)),
                Some(Command::Refresh) => {} // A refresh is already pending.
                Some(Command::ReadSettings) if !connected => {
                    dispatch(Event::Settings(Err(ClientError::Disconnected)));
                }
                Some(Command::ReadSettings) if settings_read.is_some() => {}
                Some(Command::ReadSettings) => {
                    let request = ClientRequest::MachineSettings { machine: session.machine.clone() };
                    match session.client.try_submit(request) {
                        Ok(id) => settings_read = Some(id),
                        // The page waits for this answer: say why it was not read.
                        Err(error) => dispatch(Event::Settings(Err(not_admitted(error)))),
                    }
                }
                Some(Command::Read(ClientRequest::PlanFacts { reader_request, execution, cursor })) => {
                    if !connected {
                        dispatch(Event::PlanPage { reader_request, execution, cursor, result: Err(ClientError::Disconnected) });
                    } else {
                        match session.client.try_submit(ClientRequest::PlanFacts { reader_request, execution: execution.clone(), cursor }) {
                            Ok(id) => { plans.insert(id, (reader_request, execution, cursor)); }
                            Err(error) => dispatch(Event::PlanPage { reader_request, execution, cursor, result: Err(not_admitted(error)) }),
                        }
                    }
                }
                Some(Command::Read(ClientRequest::ReportPage(page))) => {
                    if !connected {
                        dispatch(page.finish(Err(ClientError::Disconnected)));
                    } else {
                        match session.client.try_submit(ClientRequest::ReportPage(page.clone())) {
                            Ok(id) => { reports.insert(id, page); }
                            Err(error) => dispatch(page.finish(Err(not_admitted(error)))),
                        }
                    }
                }
                Some(Command::Read(ClientRequest::Board { project })) => {
                    if !refresh.reading.contains(&project) {
                        refresh.boards.retain(|key| key != &project);
                        pending_board = Some(project);
                    }
                }
                Some(Command::Read(ClientRequest::FollowHistory { execution, request })) => {
                    let submitted = ClientRequest::FollowHistory { execution: execution.clone(), request };
                    match session.client.try_submit(submitted) {
                        Ok(id) => {
                            follow = Some((id, execution.clone(), None));
                            let facts = ClientRequest::SettledProjectFacts {
                                scope: ReadScope::Execution(execution.clone()),
                            };
                            match session.client.try_submit(facts) {
                                Ok(id) => refresh.facts.pending = Some(id),
                                Err(SubmitError::Full) => refresh.facts.queue(&execution),
                                Err(error) => dispatch(Event::SubmitFailed(error)),
                            }
                        }
                        Err(error) => dispatch(Event::FollowNotAdmitted(execution, error)),
                    }
                }
                Some(Command::Read(ClientRequest::NextHistoryFrame { subscription })) => {
                    // A pull for a stream that is no longer the latest follow's would only
                    // be refused as closed; its end (or the new stream) is on its way.
                    if follow.as_ref().is_some_and(|(_, _, stream)| *stream == Some(subscription)) {
                        match session.client.try_submit(ClientRequest::NextHistoryFrame { subscription }) {
                            Ok(id) => {
                                frames.insert(id);
                            }
                            Err(error) => dispatch(Event::FrameNotAdmitted(subscription, error)),
                        }
                    }
                }
                Some(Command::Read(request)) => {
                    if let Err(error) = session.client.try_submit(request) {
                        dispatch(Event::SubmitFailed(error));
                    }
                }
                Some(Command::Unsubscribe(id)) => {
                    if let Err(error) = session.client.try_unsubscribe(id) {
                        dispatch(Event::SubmitFailed(error));
                    }
                }
                Some(command) => data.navigation(command, &mut dispatch),
                None => break,
            }
        }
    }
    drop(session.inbox);
    if session.client.shutdown_and_join().is_err() {
        dispatch(Event::State(StartupState::Unavailable));
    }
}

/// Why the transport did not take a request, in the shell's words.
fn not_admitted(error: SubmitError) -> ClientError {
    ClientError::Unavailable {
        reason: match error {
            SubmitError::Full => "The machine is busy and did not answer in time. Try again.",
            SubmitError::Closed => "Workspace client is no longer accepting requests",
            SubmitError::Unsupported => "This client cannot make that request.",
        }
        .into(),
    }
}

fn read_machine(
    session: &Session,
    new_connection: bool,
    dispatch: &mut impl FnMut(Event),
) -> HashSet<RequestId> {
    dispatch(Event::MachineReadsStarted { new_connection });
    let machine = &session.machine;
    let mut pending = HashSet::new();
    for request in [
        ClientRequest::Capabilities {
            machine: machine.clone(),
        },
        ClientRequest::Projects {
            machine: machine.clone(),
        },
        ClientRequest::MachineOverview {
            machine: machine.clone(),
        },
    ] {
        match session.client.try_submit(request) {
            Ok(id) => {
                pending.insert(id);
            }
            Err(error) => dispatch(Event::SubmitFailed(error)),
        }
    }
    if pending.is_empty() {
        dispatch(Event::MachineReadsFinished {
            registry_read: false,
        });
    }
    pending
}

fn machine_rows(changes: ChangeSet<MachineId, Machine>, dispatch: &mut impl FnMut(Event)) {
    if !changes.is_empty() {
        dispatch(Event::Machines(changes));
    }
}

#[derive(Default)]
struct BoardRefresh {
    registry: bool,
    boards: VecDeque<ProjectKey>,
    reading: HashSet<ProjectKey>,
    facts: ExecutionReads,
    decisions: ExecutionReads,
}

impl BoardRefresh {
    fn queue_board(&mut self, project: &ProjectKey) {
        if !self.boards.contains(project) {
            self.boards.push_back(project.clone());
        }
    }

    fn next_board(&mut self, store: &WorkspaceStore) -> Option<ProjectKey> {
        let projects = &store.snapshot().projects;
        self.boards.retain(|key| projects.contains_key(key));
        let at = self
            .boards
            .iter()
            .position(|key| !self.reading.contains(key))?;
        self.boards.remove(at)
    }

    fn needed(&self) -> bool {
        self.registry
            || !self.boards.is_empty()
            || !self.facts.queue.is_empty()
            || !self.decisions.queue.is_empty()
    }
}

// Coalesce bursts per execution. A push during a read leaves one trailing
// request, behind any other conversations that are already waiting.
#[derive(Default)]
struct ExecutionReads {
    queue: VecDeque<ExecutionKey>,
    pending: Option<RequestId>,
}

impl ExecutionReads {
    fn queue(&mut self, execution: &ExecutionKey) {
        if !self.queue.contains(execution) {
            self.queue.push_back(execution.clone());
        }
    }

    fn submit_next(
        &mut self,
        client: &RuntimeClient,
        store: &WorkspaceStore,
        dispatch: &mut impl FnMut(Event),
        request: impl Fn(&ExecutionKey) -> Option<ClientRequest>,
    ) {
        if self.pending.is_some() {
            return;
        }
        while let Some(key) = self.queue.pop_front() {
            if !store
                .snapshot()
                .projects
                .get(&key.task.project)
                .is_some_and(|p| p.belongs_to_current_execution(&key))
            {
                continue;
            }
            let Some(request) = request(&key) else {
                continue;
            };
            match client.try_submit(request) {
                Ok(id) => self.pending = Some(id),
                Err(SubmitError::Full) => self.queue.push_front(key),
                Err(error) => dispatch(Event::SubmitFailed(error)),
            }
            break;
        }
    }
}

// Recheck the accepted cursor when the queue drains. A later history frame
// may already have supplied the complete snapshot or changed the revision.
fn missing_decisions(store: &WorkspaceStore, execution: &ExecutionKey) -> Option<ClientRequest> {
    let history = store
        .snapshot()
        .projects
        .get(&execution.task.project)?
        .history(execution)?;
    let revision = history.decision_revision.as_ref()?;
    (history.confirmed_decision_revision.as_ref() != Some(revision)).then(|| {
        ClientRequest::Decisions {
            execution: execution.clone(),
            expected_revision: Some(revision.clone()),
        }
    })
}

fn apply_input(
    store: &mut WorkspaceStore,
    input: StoreInput,
    refresh: &mut BoardRefresh,
    dispatch: &mut impl FnMut(Event),
) {
    match store.apply_board_push(input) {
        Ok(mut changes) => {
            if let Some(board) = &changes.board {
                for op in board.tasks.operations() {
                    let RowOp::Update { row, .. } = op else {
                        continue;
                    };
                    let Some(execution_id) = &row.execution_id else {
                        continue;
                    };
                    let key = ExecutionKey {
                        task: TaskKey {
                            project: board.project.clone(),
                            task_id: row.id.clone(),
                        },
                        execution_id: execution_id.clone(),
                    };
                    // A previously opened conversation can still contribute a question
                    // or running worker to Home after its stream has been replaced.
                    if let Some(session) = store
                        .snapshot()
                        .projects
                        .get(&board.project)
                        .and_then(|p| p.session(&key))
                    {
                        if session.decisions.iter().any(decision_open) {
                            refresh.decisions.queue(&key);
                        }
                        if session.workers.iter().any(|w| {
                            matches!(w.status, WorkerStatus::Working | WorkerStatus::WaitingYou)
                        }) {
                            refresh.facts.queue(&key);
                        }
                    }
                }
            }
            if let Some((execution, _)) = &changes.history {
                if missing_decisions(store, execution).is_some() {
                    refresh.decisions.queue(execution);
                }
            }
            for effect in &changes.effects {
                if let StoreEffect::Refresh { scope, .. } = effect {
                    match scope {
                        ReadScope::Project(key) if store.snapshot().projects.contains_key(key) => {
                            refresh.queue_board(key);
                        }
                        ReadScope::Machine(_) => {
                            refresh.registry = true;
                            for project in store.snapshot().projects.keys() {
                                refresh.queue_board(project);
                            }
                        }
                        ReadScope::Project(_) => refresh.registry = true,
                        _ => {}
                    }
                }
            }
            machine_rows(std::mem::take(&mut changes.machines), dispatch);
            // An accepted board or history page is also a read completion, even with no
            // row changes (a conversation with nothing said yet has been read).
            if changes.board.is_some()
                || changes.history.is_some()
                || changes.rows_changed()
                || !changes.effects.is_empty()
            {
                dispatch(Event::Store(Box::new(changes)));
            }
        }
        Err(crate::store::StoreError::UnregisteredProject) => refresh.registry = true,
        Err(_) => dispatch(Event::StoreRejected),
    }
}

#[cfg(all(test, unix, feature = "remote"))]
mod tests {
    use super::*;

    #[test]
    fn board_pushes_coalesce_while_a_read_is_pending_and_do_not_block_other_projects() {
        let machine = MachineId::from("local");
        let project = |id: &str| Project {
            id: id.into(),
            machine_id: machine.clone(),
            name: id.into(),
            repository: format!("/{id}"),
            open_branch: None,
            default_branch: None,
            activated: Some(true),
            issue: None,
            issue_cause: None,
        };
        let mut store = WorkspaceStore::default();
        store
            .register_projects(&machine, vec![project("a"), project("b")])
            .unwrap();
        let mut refresh = BoardRefresh::default();
        let push = || StoreInput::Invalidate {
            scope: ReadScope::Machine(machine.clone()),
            connection_generation: 1,
            reason: crate::model::RefreshReason::Invalidated,
        };
        apply_input(&mut store, push(), &mut refresh, &mut |_| {});
        let first = refresh.next_board(&store).unwrap();
        refresh.reading.insert(first.clone());
        for _ in 0..3 {
            apply_input(&mut store, push(), &mut refresh, &mut |_| {});
        }
        assert_ne!(refresh.next_board(&store).unwrap(), first);
        assert!(refresh.next_board(&store).is_none());
        refresh.reading.remove(&first);
        assert_eq!(refresh.next_board(&store), Some(first));
        assert!(refresh.next_board(&store).is_none());
    }

    #[test]
    fn startup_never_picks_among_paired_machines_without_a_valid_saved_choice() {
        let pairs = [("one".into(), "One".into()), ("two".into(), "Two".into())];
        assert_eq!(choose_pair(&[], None), Err(StartupState::Unpaired));
        assert_eq!(choose_pair(&pairs[..1], None), Ok(&pairs[0]));
        assert_eq!(
            choose_pair(&pairs, None),
            Err(StartupState::PairingSelectionRequired)
        );
        assert_eq!(
            choose_pair(&pairs, Some("forgotten")),
            Err(StartupState::PairingSelectionRequired)
        );
        assert_eq!(choose_pair(&pairs, Some("two")), Ok(&pairs[1]));
    }
}

use super::{diagnostics::Traffic, scoped_streams::HistoryStream};
use crate::{
    client::{
        dispatch::{self, is_mutation, machine_of, project_of, request_scope, scope_valid},
        ClientError, ClientEvent, ClientInbox, ClientProfile, ClientReply, ClientRequest,
        RequestId, SubmitError, SubscriptionId, WorkspaceClient,
    },
    model::{
        ConnectionInfo, ConnectionPath, ConnectionState, MachineId, ProjectKey, ProjectionUpdate,
        ReadIdentity, ReadScope, RefreshReason, StoreInput, Version,
    },
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch, Mutex as AsyncMutex, Notify, OnceCell, OwnedSemaphorePermit, Semaphore},
    task::{AbortHandle, JoinSet},
};
use workspace_client::{BoxFuture, Bridge, Connector};
use workspace_protocol::events::DeltaBatch;

const MAX_REQUESTS: usize = 48;
const MAX_SUBSCRIPTIONS: usize = 32;
static GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub struct RuntimeConfig {
    pub queue_capacity: usize,
    pub event_capacity: usize,
    pub startup_grace: Duration,
    pub reconnect_grace: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 64,
            event_capacity: 64,
            startup_grace: workspace_client::bridge::STARTUP_DEADLINE,
            reconnect_grace: workspace_client::bridge::RECONNECT_GRACE,
        }
    }
}

impl RuntimeConfig {
    fn queue_capacity(&self) -> usize {
        self.queue_capacity.clamp(1, 256)
    }
    fn event_capacity(&self) -> usize {
        self.event_capacity.clamp(1, 256)
    }
}

pub struct RuntimeClient {
    worker: Option<thread::JoinHandle<()>>,
    commands: mpsc::Sender<Control>,
    shutdown: watch::Sender<bool>,
    sequence: AtomicU64,
    admitted: Arc<Semaphore>,
    traffic: Arc<Traffic>,
}

type WorkerWiring = (
    RuntimeClient,
    ClientInbox,
    mpsc::Receiver<Control>,
    watch::Receiver<bool>,
    mpsc::Sender<ClientEvent>,
);

impl RuntimeClient {
    fn wire(config: &RuntimeConfig) -> WorkerWiring {
        let (commands, receive) = mpsc::channel(config.queue_capacity());
        let (sender, events) = mpsc::channel(config.event_capacity());
        let (shutdown, stopped) = watch::channel(false);
        (
            Self {
                worker: None,
                commands,
                shutdown,
                sequence: AtomicU64::new(1),
                admitted: Arc::new(Semaphore::new(MAX_REQUESTS)),
                traffic: Arc::new(Traffic::default()),
            },
            ClientInbox::new(events),
            receive,
            stopped,
            sender,
        )
    }

    /// Start a client around a trusted connector. Normally use the local or paired
    /// constructors; this seam also supports in-process protocol fixture peers.
    pub fn with_connector(
        machine: MachineId,
        profile: ClientProfile,
        connector: Arc<dyn Connector>,
        config: RuntimeConfig,
    ) -> std::io::Result<(Self, ClientInbox)> {
        Self::spawn(machine, profile, config, move || {
            Ok(Endpoint::new(connector))
        })
    }

    pub(crate) fn spawn(
        machine: MachineId,
        profile: ClientProfile,
        config: RuntimeConfig,
        open: impl FnOnce() -> Result<Endpoint, String> + Send + 'static,
    ) -> std::io::Result<(Self, ClientInbox)> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (mut client, inbox, receive, stopped, sender) = Self::wire(&config);
        let traffic = client.traffic.clone();
        let startup_machine = machine.clone();
        client.worker = Some(
            thread::Builder::new()
                .name("workspace-client-io".into())
                .spawn(move || {
                    runtime.block_on(async move {
                        match open() {
                            Ok(mut endpoint) => {
                                let shutdown = endpoint.shutdown.take();
                                supervise(
                                    machine, profile, endpoint, config, traffic, receive, stopped,
                                    sender,
                                )
                                .await;
                                if let Some(shutdown) = shutdown {
                                    // Let the owned transport close while its runtime is still alive.
                                    let _ =
                                        tokio::time::timeout(Duration::from_secs(3), shutdown())
                                            .await;
                                }
                            }
                            Err(reason) => {
                                let _ = sender
                                    .send(ClientEvent::Connection {
                                        machine: startup_machine,
                                        generation: next_generation(),
                                        info: ConnectionInfo {
                                            state: ConnectionState::Unavailable,
                                            reason: Some(reason),
                                            path: None,
                                        },
                                    })
                                    .await;
                            }
                        }
                    });
                })?,
        );
        Ok((client, inbox))
    }

    /// The window lifecycle joins its owned I/O worker after signalling shutdown.
    /// Pairing-controller clients are attached tasks, not separate threads.
    pub(crate) fn shutdown_and_join(mut self) -> thread::Result<()> {
        self.close();
        self.worker.take().map_or(Ok(()), thread::JoinHandle::join)
    }

    #[cfg(all(unix, feature = "remote"))]
    pub(crate) fn attach(
        machine: MachineId,
        endpoint: Endpoint,
        config: RuntimeConfig,
    ) -> (Self, ClientInbox, watch::Sender<bool>) {
        let (client, inbox, receive, stopped, sender) = Self::wire(&config);
        tokio::spawn(supervise(
            machine,
            ClientProfile::Phone,
            endpoint,
            config,
            client.traffic.clone(),
            receive,
            stopped,
            sender,
        ));
        let shutdown = client.shutdown.clone();
        (client, inbox, shutdown)
    }

    /// Counters are safe to read from a main-loop stall probe; no payloads are kept.
    pub fn traffic(&self) -> Arc<Traffic> {
        self.traffic.clone()
    }

    fn next_request_id(&self) -> Result<RequestId, SubmitError> {
        self.sequence
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(RequestId)
            .map_err(|_| SubmitError::Closed)
    }

    /// Wait for both transport limits. Cancelling before submission returns
    /// any acquired capacity without sending the request.
    pub(crate) async fn submit_board_when_ready(
        &self,
        project: &ProjectKey,
    ) -> Result<(), SubmitError> {
        if *self.shutdown.borrow() || self.commands.is_closed() {
            return Err(SubmitError::Closed);
        }
        let admitted = self
            .admitted
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| SubmitError::Closed)?;
        let slot = self
            .commands
            .reserve()
            .await
            .map_err(|_| SubmitError::Closed)?;
        if *self.shutdown.borrow() {
            return Err(SubmitError::Closed);
        }
        slot.send(Control::Submit(
            self.next_request_id()?,
            Box::new(ClientRequest::Board {
                project: project.clone(),
            }),
            admitted,
        ));
        Ok(())
    }

    fn send(&self, control: Control) -> Result<(), SubmitError> {
        if *self.shutdown.borrow() {
            return Err(SubmitError::Closed);
        }
        self.commands
            .try_send(control)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SubmitError::Full,
                mpsc::error::TrySendError::Closed(_) => SubmitError::Closed,
            })
    }
}

impl WorkspaceClient for RuntimeClient {
    fn try_submit(&self, request: ClientRequest) -> Result<RequestId, SubmitError> {
        if *self.shutdown.borrow() || self.commands.is_closed() {
            return Err(SubmitError::Closed);
        }
        let permit = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|_| SubmitError::Full)?;
        let id = self.next_request_id()?;
        self.send(Control::Submit(id, Box::new(request), permit))?;
        Ok(id)
    }

    fn try_cancel(&self, request: RequestId) -> Result<(), SubmitError> {
        self.send(Control::Cancel(request))
    }

    fn try_unsubscribe(&self, subscription: SubscriptionId) -> Result<(), SubmitError> {
        self.send(Control::Unsubscribe(subscription))
    }

    fn close(&self) {
        self.shutdown.send_replace(true);
    }
}

impl Drop for RuntimeClient {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct Endpoint {
    pub shutdown: Option<Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>>,
    pub connector: Arc<dyn Connector>,
    pub path: Box<dyn Fn() -> Option<ConnectionPath> + Send + Sync>,
}

impl Endpoint {
    fn new(connector: Arc<dyn Connector>) -> Self {
        Self {
            shutdown: None,
            connector,
            path: Box::new(|| None),
        }
    }
}

enum Control {
    Submit(RequestId, Box<ClientRequest>, OwnedSemaphorePermit),
    Cancel(RequestId),
    Unsubscribe(SubscriptionId),
}

#[derive(Clone)]
struct Connection {
    generation: u64,
    info: ConnectionInfo,
}

enum Incoming {
    Event(Value),
    Connection(Connection),
    Overflow(Connection),
}

struct BridgeQueue {
    held: VecDeque<Incoming>,
    last: Connection,
    capacity: usize,
    connected: bool,
    overflow: bool,
}

impl BridgeQueue {
    fn push(&mut self, value: Value, path: &dyn Fn() -> Option<ConnectionPath>) {
        let item = if value["type"] == "connection" {
            let state = match value["state"].as_str() {
                Some("connecting") => ConnectionState::Connecting,
                Some("connected") => {
                    if self.connected {
                        self.last.generation = next_generation();
                    }
                    self.connected = true;
                    ConnectionState::Connected
                }
                Some("disconnected" | "unavailable") => {
                    let state = if value["state"] == "unavailable" {
                        ConnectionState::Unavailable
                    } else {
                        ConnectionState::Disconnected
                    };
                    if self.last.info.state == ConnectionState::Connected {
                        self.last.generation = next_generation();
                    }
                    state
                }
                _ => return,
            };
            self.last.info = ConnectionInfo {
                state,
                reason: value["reason"].as_str().map(str::to_owned),
                path: (state == ConnectionState::Connected).then(path).flatten(),
            };
            Incoming::Connection(self.last.clone())
        } else {
            Incoming::Event(value)
        };
        if self.held.len() >= self.capacity {
            self.held.clear();
            self.overflow = true;
        }
        // Once a gap exists, no queued delta is authoritative. Snapshot the
        // latest connection state separately and resync every active scope.
        if !self.overflow {
            self.held.push_back(item);
        }
    }

    fn pop(&mut self) -> Option<Incoming> {
        if std::mem::take(&mut self.overflow) {
            Some(Incoming::Overflow(self.last.clone()))
        } else {
            self.held.pop_front()
        }
    }
}

struct Pending {
    read: ReadIdentity,
    mutation: bool,
    abort: AbortHandle,
    _permit: OwnedSemaphorePermit,
    history: Option<SubscriptionId>,
}

struct Finished {
    request: RequestId,
    read: ReadIdentity,
    reply: Result<(ClientReply, bool), ClientError>,
}

struct Session {
    machine: MachineId,
    generation: u64,
    connection: Option<ConnectionInfo>,
    capabilities: Arc<OnceCell<crate::model::Capabilities>>,
    bridge: Arc<Bridge>,
    connector: Arc<dyn Connector>,
    profile: ClientProfile,
    sender: mpsc::Sender<ClientEvent>,
    streams: Vec<(SubscriptionId, ReadScope)>,
    history: Option<(SubscriptionId, ReadScope, Arc<AsyncMutex<HistoryStream>>)>,
    pending: HashMap<RequestId, Pending>,
    positions: HashMap<ProjectKey, (String, Version)>,
    order: u64,
    traffic: Arc<Traffic>,
}

#[allow(clippy::too_many_arguments)]
async fn supervise(
    machine: MachineId,
    profile: ClientProfile,
    endpoint: Endpoint,
    config: RuntimeConfig,
    traffic: Arc<Traffic>,
    receive: mpsc::Receiver<Control>,
    mut stopped: watch::Receiver<bool>,
    sender: mpsc::Sender<ClientEvent>,
) {
    let closed = sender.clone();
    tokio::select! {
        biased;
        _ = stopped.wait_for(|stop| *stop) => {}
        _ = closed.closed() => {}
        _ = run(machine, profile, endpoint, config, traffic, receive, sender) => {}
    }
}

async fn run(
    machine: MachineId,
    profile: ClientProfile,
    endpoint: Endpoint,
    config: RuntimeConfig,
    traffic: Arc<Traffic>,
    mut receive: mpsc::Receiver<Control>,
    sender: mpsc::Sender<ClientEvent>,
) {
    let connector = endpoint.connector;
    let bridge = match profile {
        ClientProfile::Desktop => Bridge::new(connector.clone()),
        ClientProfile::Phone => Bridge::phone(connector.clone()),
    }
    .with_startup_grace(config.startup_grace);
    let bridge = Arc::new(bridge);
    let generation = next_generation();
    let mut session = Session {
        machine,
        generation,
        connection: None,
        capabilities: Arc::new(OnceCell::new()),
        bridge: bridge.clone(),
        connector,
        sender,
        streams: Vec::new(),
        history: None,
        pending: HashMap::new(),
        positions: HashMap::new(),
        order: 0,
        traffic: traffic.clone(),
        profile,
    };
    let queue = Arc::new(Mutex::new(BridgeQueue {
        held: VecDeque::new(),
        last: Connection {
            generation,
            info: ConnectionInfo {
                state: ConnectionState::Connecting,
                reason: None,
                path: None,
            },
        },
        capacity: config.event_capacity(),
        connected: false,
        overflow: false,
    }));
    let ready = Arc::new(Notify::new());
    let mut pump = JoinSet::new();
    let (writer, wake) = (queue.clone(), ready.clone());
    pump.spawn(async move {
        bridge
            .subscribe_with(
                move |value| {
                    writer
                        .lock()
                        .expect("bridge queue")
                        .push(value, &endpoint.path);
                    wake.notify_one();
                },
                config.reconnect_grace,
            )
            .await;
    });
    let mut jobs = JoinSet::new();
    loop {
        let incoming = queue.lock().expect("bridge queue").pop();
        if let Some(item) = incoming {
            session.incoming(item).await;
            // Under steady traffic, let requests and completed reads take a turn.
            if let Some(Ok(done)) = jobs.try_join_next() {
                session.finished(done).await;
            }
            if let Ok(message) = receive.try_recv() {
                session.control(message, &mut jobs).await;
            }
            continue;
        }
        tokio::select! {
            _ = ready.notified() => {}
            _ = pump.join_next() => break,
            Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                if let Ok(done) = result { session.finished(done).await; }
            }
            command = receive.recv() => {
                let Some(command) = command else { break; };
                session.control(command, &mut jobs).await;
            }
        }
    }
}

impl Session {
    fn identity(&mut self, scope: ReadScope) -> ReadIdentity {
        self.order += 1;
        ReadIdentity {
            scope,
            order: self.order,
            connection_generation: self.generation,
            service_generation: None,
            version: None,
            high_watermark: None,
        }
    }

    async fn emit(&self, event: ClientEvent) {
        let _ = self.sender.send(event).await;
    }

    async fn reply(
        &self,
        request: RequestId,
        read: ReadIdentity,
        result: Result<ClientReply, ClientError>,
    ) {
        self.emit(ClientEvent::Reply {
            request,
            read,
            result,
        })
        .await;
    }

    async fn control(&mut self, control: Control, jobs: &mut JoinSet<Finished>) {
        let (id, request, permit) = match control {
            Control::Submit(id, request, permit) => (id, *request, permit),
            Control::Cancel(id) => {
                if let Some(pending) = self.pending.remove(&id) {
                    pending.abort.abort();
                    if let Some(history) = pending.history {
                        self.end_history(history, Some(ClientError::Cancelled))
                            .await;
                    }
                    self.reply(
                        id,
                        pending.read,
                        Err(if pending.mutation {
                            ClientError::OutcomeUnknown
                        } else {
                            ClientError::Cancelled
                        }),
                    )
                    .await;
                }
                return;
            }
            Control::Unsubscribe(id) => {
                if self
                    .history
                    .as_ref()
                    .is_some_and(|(active, _, _)| *active == id)
                {
                    self.end_history(id, None).await;
                } else if let Some(at) = self.streams.iter().position(|(active, _)| *active == id) {
                    self.streams.remove(at);
                    self.emit(ClientEvent::SubscriptionEnded {
                        subscription: id,
                        error: None,
                    })
                    .await;
                }
                return;
            }
        };
        let history_id = match &request {
            ClientRequest::NextHistoryFrame { subscription } => Some(*subscription),
            _ => None,
        };
        let scope = request_scope(&request).or_else(|| {
            self.history
                .as_ref()
                .filter(|(active, _, _)| Some(*active) == history_id)
                .map(|(_, scope, _)| scope.clone())
        });
        let mut read = self.identity(
            scope
                .clone()
                .unwrap_or_else(|| ReadScope::Machine(self.machine.clone())),
        );
        if scope.is_none() {
            return self
                .reply(
                    id,
                    read,
                    Err(dispatch::refused("history_closed", "history_closed")),
                )
                .await;
        }
        if !scope_valid(&read.scope) || machine_of(&read.scope) != &self.machine {
            let error = if self.profile == ClientProfile::Phone
                && machine_of(&read.scope) != &self.machine
            {
                dispatch::refused("machine_not_open", "machine_not_open")
            } else {
                dispatch::policy_refused()
            };
            return self.reply(id, read, Err(error)).await;
        }
        let subscription = SubscriptionId(id.0);
        match request {
            ClientRequest::Subscribe { scope } => {
                if self.streams.len() >= MAX_SUBSCRIPTIONS {
                    return self
                        .reply(
                            id,
                            read,
                            Err(dispatch::refused(
                                "machine_busy",
                                "The machine is busy and did not answer in time. Try again.",
                            )),
                        )
                        .await;
                }
                self.streams.push((subscription, scope));
                self.reply(id, read, Ok(ClientReply::Subscribed(subscription)))
                    .await;
                return;
            }
            ClientRequest::FollowHistory { execution, request } => {
                if self.profile != ClientProfile::Desktop {
                    return self.reply(id, read, Err(dispatch::policy_refused())).await;
                }
                match HistoryStream::new(execution, request) {
                    Ok(history) => {
                        if let Some((old, _, _)) = &self.history {
                            self.end_history(*old, None).await;
                        }
                        self.history = Some((
                            subscription,
                            ReadScope::Execution(history.key.clone()),
                            Arc::new(AsyncMutex::new(history)),
                        ));
                        self.reply(id, read, Ok(ClientReply::Subscribed(subscription)))
                            .await;
                    }
                    Err(error) => self.reply(id, read, Err(error)).await,
                }
                return;
            }
            _ => {}
        }
        let original = read.clone();
        let mutation = is_mutation(&request);
        let abort = if let Some(history_id) = history_id {
            if self
                .pending
                .values()
                .any(|entry| entry.history == Some(history_id))
            {
                return self
                    .reply(
                        id,
                        read,
                        Err(dispatch::refused("history_closed", "history_closed")),
                    )
                    .await;
            }
            let history = self.history.as_ref().expect("bound stream").2.clone();
            let connector = self.connector.clone();
            self.traffic.request("native.history.follow");
            jobs.spawn(async move {
                let reply = history.lock().await.next(&*connector, &mut read).await;
                Finished {
                    request: id,
                    read,
                    reply,
                }
            })
        } else {
            let (bridge, connector, caps, profile) = (
                self.bridge.clone(),
                self.connector.clone(),
                self.capabilities.clone(),
                self.profile,
            );
            self.traffic.request(request_name(&request));
            jobs.spawn(async move {
                let reply = dispatch::ordinary(&bridge, profile, &caps, request, &mut read)
                    .await
                    .map(|reply| (reply, false))
                    .map_err(|err| match err {
                        ClientError::Unavailable { .. } => connector
                            .unavailable()
                            .map(|reason| ClientError::Unavailable { reason })
                            .unwrap_or(err),
                        other => other,
                    });
                Finished {
                    request: id,
                    read,
                    reply,
                }
            })
        };
        self.pending.insert(
            id,
            Pending {
                read: original,
                mutation,
                abort,
                _permit: permit,
                history: history_id,
            },
        );
    }

    async fn end_history(&mut self, id: SubscriptionId, error: Option<ClientError>) {
        if self
            .history
            .as_ref()
            .is_none_or(|(active, _, _)| *active != id)
        {
            return;
        }
        self.history.take();
        if let Some(request) = self
            .pending
            .iter()
            .find_map(|(id_request, p)| (p.history == Some(id)).then_some(*id_request))
        {
            if let Some(p) = self.pending.remove(&request) {
                p.abort.abort();
                self.reply(
                    request,
                    p.read,
                    Err(error.clone().unwrap_or(ClientError::Cancelled)),
                )
                .await;
            }
        }
        self.emit(ClientEvent::SubscriptionEnded {
            subscription: id,
            error,
        })
        .await;
    }

    async fn finished(&mut self, done: Finished) {
        let Some(pending) = self.pending.remove(&done.request) else {
            return;
        };
        let (read, reply) = if done.read.connection_generation != self.generation {
            (
                pending.read,
                Err(if pending.mutation {
                    ClientError::OutcomeUnknown
                } else {
                    ClientError::Cancelled
                }),
            )
        } else {
            (done.read, done.reply)
        };
        let end = reply.as_ref().is_err() || reply.as_ref().is_ok_and(|(_, end)| *end);
        let error = reply.as_ref().err().cloned();
        self.reply(done.request, read, reply.map(|(reply, _)| reply))
            .await;
        if let Some(history) = pending.history.filter(|_| end) {
            self.end_history(history, error).await;
        }
    }

    async fn connection(&mut self, connection: Connection) {
        if self.generation == connection.generation
            && self.connection.as_ref() == Some(&connection.info)
        {
            return;
        }
        let new_generation = self.generation != connection.generation;
        let lost = matches!(
            connection.info.state,
            ConnectionState::Disconnected | ConnectionState::Unavailable
        );
        self.generation = connection.generation;
        self.connection = Some(connection.info.clone());
        self.emit(ClientEvent::Connection {
            machine: self.machine.clone(),
            generation: self.generation,
            info: connection.info,
        })
        .await;
        if new_generation || lost {
            self.positions.clear();
            self.capabilities = Arc::new(OnceCell::new());
            if let Some((id, _, _)) = &self.history {
                self.end_history(*id, Some(ClientError::Disconnected)).await;
            }
            self.invalidate(
                None,
                if new_generation {
                    RefreshReason::Reconnected
                } else {
                    RefreshReason::Invalidated
                },
            )
            .await;
        }
    }

    async fn incoming(&mut self, incoming: Incoming) {
        let event = match incoming {
            Incoming::Connection(connection) => return self.connection(connection).await,
            Incoming::Overflow(connection) => {
                self.connection(connection).await;
                self.positions.clear();
                return self.invalidate(None, RefreshReason::ResyncRequired).await;
            }
            Incoming::Event(event) => event,
        };
        self.traffic.event();
        let project = event["projectId"]
            .as_str()
            .filter(|id| dispatch::valid_id(id))
            .map(|id| ProjectKey {
                machine_id: self.machine.clone(),
                project_id: id.into(),
            });
        match event["type"].as_str() {
            Some("native_delta") => {
                let Some(project) = project else {
                    return;
                };
                if !self
                    .streams
                    .iter()
                    .any(|(_, scope)| project_of(scope).is_none_or(|own| own == &project))
                {
                    return;
                }
                let Ok(batch) = dispatch::decode::<DeltaBatch>(event["batch"].clone()) else {
                    return self
                        .invalidate(Some(&project), RefreshReason::ResyncRequired)
                        .await;
                };
                if let Some((generation, through)) = self.positions.get(&project) {
                    if generation == &batch.generation && batch.through_sequence <= *through {
                        return;
                    }
                    if generation != &batch.generation
                        || through.get().checked_add(1) != Some(batch.from_sequence.get())
                    {
                        self.positions.remove(&project);
                        return self
                            .invalidate(Some(&project), RefreshReason::ResyncRequired)
                            .await;
                    }
                }
                if self.positions.len() >= 256 && !self.positions.contains_key(&project) {
                    self.positions.clear();
                    self.invalidate(None, RefreshReason::ResyncRequired).await;
                }
                self.positions.insert(
                    project.clone(),
                    (batch.generation.clone(), batch.through_sequence),
                );
                let mut read = self.identity(ReadScope::Project(project.clone()));
                read.service_generation = Some(batch.generation.clone());
                read.high_watermark = Some(batch.through_sequence);
                let update = Box::new(ProjectionUpdate::Delta(batch));
                for (id, scope) in &self.streams {
                    if project_of(scope).is_some_and(|own| own != &project) {
                        continue;
                    }
                    let input = match scope {
                        ReadScope::Project(_) | ReadScope::Machine(_) => StoreInput::Projection {
                            read: read.clone(),
                            update: clone_delta(&update),
                        },
                        _ => StoreInput::Invalidate {
                            scope: scope.clone(),
                            connection_generation: self.generation,
                            reason: RefreshReason::Invalidated,
                        },
                    };
                    self.emit(ClientEvent::Subscription {
                        subscription: *id,
                        input: Box::new(input),
                    })
                    .await;
                }
            }
            Some("native_resync") => {
                if let Some(project) = &project {
                    self.positions.remove(project);
                }
                self.invalidate(project.as_ref(), RefreshReason::ResyncRequired)
                    .await;
            }
            Some("sidebar_seen" | "project_state" | "invalidated" | "refresh") => {
                self.invalidate(project.as_ref(), RefreshReason::Invalidated)
                    .await
            }
            _ => {}
        }
    }

    async fn invalidate(&self, project: Option<&ProjectKey>, reason: RefreshReason) {
        for (id, scope) in &self.streams {
            if let Some(project) = project {
                if project_of(scope).is_some_and(|own| own != project) {
                    continue;
                }
            }
            let scope = match (scope, project) {
                (ReadScope::Machine(_), Some(project)) => ReadScope::Project(project.clone()),
                _ => scope.clone(),
            };
            self.emit(ClientEvent::Subscription {
                subscription: *id,
                input: Box::new(StoreInput::Invalidate {
                    scope,
                    connection_generation: self.generation,
                    reason: reason.clone(),
                }),
            })
            .await;
        }
    }
}

fn clone_delta(update: &ProjectionUpdate) -> Box<ProjectionUpdate> {
    let ProjectionUpdate::Delta(batch) = update else {
        unreachable!()
    };
    Box::new(ProjectionUpdate::Delta(batch.clone()))
}

fn request_name(request: &ClientRequest) -> &'static str {
    match request {
        ClientRequest::Capabilities { .. } => "service.capabilities",
        ClientRequest::Projects { .. } => "projects.list",
        ClientRequest::Board { .. } => "native.board",
        ClientRequest::ProjectStatus { .. } => "projects.status",
        ClientRequest::Query { .. } => "native.query",
        ClientRequest::Command { .. } => "workspace",
        ClientRequest::ProjectFacts { .. } | ClientRequest::SettledProjectFacts { .. } => {
            "machine.call:product.facts"
        }
        ClientRequest::PlanFacts { .. } => "machine.call:workers",
        ClientRequest::RepositoryFacts { .. } => "machine.call:repo.snapshot",
        ClientRequest::MachineOverview { .. } => "machine.call:overview",
        ClientRequest::MachineSettings { .. } => "machine.call:config.read",
        ClientRequest::SearchDirectories { .. } => "directories.search",
        ClientRequest::ListFolders { .. } => "machine.call:repo.list",
        ClientRequest::ReportTitle { .. } | ClientRequest::ReportPage(_) => "reports.read",
        ClientRequest::Decisions { .. } => "decisions.list",
        ClientRequest::LiveSprintGraph { .. } => "machine.call:product.sprint",
        ClientRequest::SidebarRead { .. } => "sidebar.read",
        ClientRequest::SidebarMarkSeen { .. } => "sidebar.markSeen",
        _ => "other",
    }
}

//! Exactly one current pairing, with results and selection sent to the app through a mailbox.
use super::{
    remote::{endpoint, machine_state},
    scoped_streams::watch_moments,
    MomentInbox, RemoteConfig, RemoteMachineState, RemoteSession, RuntimeClient,
};
use crate::{
    client::{InboxError, SubmitError},
    model::MachineId,
};
use std::{
    collections::HashMap,
    io,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};
use tokio::{
    sync::{mpsc, watch},
    task::{AbortHandle, JoinSet},
};
use workspace_client::RemoteConnector;
use workspace_remote::{
    link::{validate_name, LinkError},
    Client, PairError, PairingAttempt, RemoteConnection,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedMachine {
    pub id: MachineId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingState {
    Connecting,
    CompareFingerprint {
        machine_name: String,
        fingerprint: String,
    },
    WaitingForOwner,
    Paired(PairedMachine),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingError {
    pub code: &'static str,
}

pub enum PairingEvent {
    Attempt {
        id: PairingId,
        result: Result<PairingState, PairingError>,
    },
    Machines {
        active: Option<MachineId>,
        machines: Vec<RemoteMachineState>,
    },
    Selected(Option<RemoteSession>),
    Moments {
        machine: MachineId,
        inbox: MomentInbox,
    },
    Error(PairingError),
}

pub struct PairingInbox(mpsc::Receiver<PairingEvent>);

impl PairingInbox {
    pub fn try_recv(&mut self) -> Result<PairingEvent, InboxError> {
        self.0.try_recv().map_err(|error| match error {
            mpsc::error::TryRecvError::Empty => InboxError::Empty,
            mpsc::error::TryRecvError::Disconnected => InboxError::Closed,
        })
    }
}

pub struct PairingController {
    commands: mpsc::Sender<Control>,
    stop: watch::Sender<bool>,
    sequence: AtomicU64,
}

enum Control {
    Begin(PairingId, String),
    Confirm(PairingId, String),
    Cancel(PairingId),
    Select(MachineId),
    Rename(MachineId, String),
    Forget(MachineId),
    Retry(MachineId),
    List,
    WatchMoments(MachineId, bool),
}

impl PairingController {
    /// Start the paired registry on a background runtime. Supply the active ID
    /// saved by the app's settings storage; a missing/forgotten ID falls back to
    /// the first paired machine. Persist subsequent selection from Machines events.
    pub fn start(
        config: RemoteConfig,
        device_name: String,
        saved: Option<MachineId>,
    ) -> io::Result<(Self, PairingInbox)> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, receive) = mpsc::channel(24);
        let (events, inbox) = mpsc::channel(24);
        let (stop, mut stopped) = watch::channel(false);
        thread::Builder::new()
            .name("workspace-paired-io".into())
            .spawn(move || {
                runtime.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = stopped.wait_for(|stop| *stop) => {}
                        _ = events.closed() => {}
                        _ = run(config, device_name, saved, receive, &events) => {}
                    }
                });
            })?;
        Ok((
            Self {
                commands,
                stop,
                sequence: AtomicU64::new(1),
            },
            PairingInbox(inbox),
        ))
    }

    fn send(&self, control: Control) -> Result<(), SubmitError> {
        if *self.stop.borrow() {
            return Err(SubmitError::Closed);
        }
        self.commands
            .try_send(control)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SubmitError::Full,
                mpsc::error::TrySendError::Closed(_) => SubmitError::Closed,
            })
    }

    /// The link is handed directly to the pairing worker; it is not returned or logged.
    pub fn try_begin(&self, link: String) -> Result<PairingId, SubmitError> {
        let id = PairingId(
            self.sequence
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| SubmitError::Closed)?,
        );
        self.send(Control::Begin(id, link))?;
        Ok(id)
    }

    /// Confirm only after the user compared the app's displayed fingerprint.
    pub fn try_confirm(&self, id: PairingId, name: String) -> Result<(), SubmitError> {
        self.send(Control::Confirm(id, name))
    }
    pub fn try_cancel(&self, id: PairingId) -> Result<(), SubmitError> {
        self.send(Control::Cancel(id))
    }
    pub fn try_select(&self, id: MachineId) -> Result<(), SubmitError> {
        self.send(Control::Select(id))
    }
    pub fn try_rename(&self, id: MachineId, name: String) -> Result<(), SubmitError> {
        self.send(Control::Rename(id, name))
    }
    pub fn try_forget(&self, id: MachineId) -> Result<(), SubmitError> {
        self.send(Control::Forget(id))
    }
    pub fn try_retry(&self, id: MachineId) -> Result<(), SubmitError> {
        self.send(Control::Retry(id))
    }
    pub fn try_list(&self) -> Result<(), SubmitError> {
        self.send(Control::List)
    }

    /// The app's notification setting owns these separate read-only streams.
    pub fn try_watch_moments(&self, id: MachineId, enabled: bool) -> Result<(), SubmitError> {
        self.send(Control::WatchMoments(id, enabled))
    }

    pub fn close(&self) {
        self.stop.send_replace(true);
    }
}

impl Drop for PairingController {
    fn drop(&mut self) {
        self.close();
    }
}

enum Work {
    Began(PairingId, Result<PairingAttempt, PairError>),
    Finished(
        PairingId,
        String,
        Result<workspace_remote::Machine, PairError>,
    ),
}

enum Attempt {
    Idle,
    Busy(PairingId, AbortHandle),
    Comparing(PairingId, Box<PairingAttempt>),
}

impl Attempt {
    fn id(&self) -> Option<PairingId> {
        match self {
            Self::Idle => None,
            Self::Busy(id, _) | Self::Comparing(id, _) => Some(*id),
        }
    }

    fn cancel(&mut self) -> Option<PairingId> {
        let id = self.id();
        if let Self::Busy(_, worker) = std::mem::replace(self, Self::Idle) {
            worker.abort();
        }
        id
    }
}

struct Registry<'a> {
    client: Client,
    config: RemoteConfig,
    device_name: String,
    connections: HashMap<MachineId, RemoteConnection>,
    active: Option<(MachineId, watch::Sender<bool>)>,
    events: &'a mpsc::Sender<PairingEvent>,
    attempt: Attempt,
    moments: HashMap<MachineId, AbortHandle>,
    jobs: JoinSet<Work>,
    probes: JoinSet<()>,
}

async fn run(
    config: RemoteConfig,
    name: String,
    saved: Option<MachineId>,
    mut receive: mpsc::Receiver<Control>,
    events: &mpsc::Sender<PairingEvent>,
) {
    let client = match config.registry() {
        Ok(client) => client,
        Err(code) => {
            let _ = events
                .send(PairingEvent::Error(PairingError { code }))
                .await;
            return;
        }
    };
    let mut registry = Registry {
        client,
        config,
        device_name: validate_name(&name).unwrap_or_else(|| "Android phone".into()),
        connections: HashMap::new(),
        active: None,
        events,
        attempt: Attempt::Idle,
        moments: HashMap::new(),
        jobs: JoinSet::new(),
        probes: JoinSet::new(),
    };
    let machines = registry.client.machines();
    let active = saved
        .filter(|id| machines.iter().any(|m| m.machine_id == id.as_str()))
        .or_else(|| machines.first().map(|m| m.machine_id.clone().into()));
    registry.select(active).await;
    for machine in machines {
        registry.probe(&machine.machine_id.into());
    }
    registry.publish().await;
    loop {
        tokio::select! {
            command = receive.recv() => {
                let Some(command) = command else { break; };
                registry.control(command).await;
            }
            Some(result) = registry.jobs.join_next(), if !registry.jobs.is_empty() => {
                if let Ok(result) = result { registry.finished(result).await; }
            }
            Some(_) = registry.probes.join_next(), if !registry.probes.is_empty() => registry.publish().await,
        }
    }
}

impl Registry<'_> {
    async fn emit(&self, event: PairingEvent) {
        let _ = self.events.send(event).await;
    }
    async fn error(&self, code: &'static str) {
        self.emit(PairingEvent::Error(PairingError { code })).await;
    }
    async fn attempt(&self, id: PairingId, result: Result<PairingState, PairingError>) {
        self.emit(PairingEvent::Attempt { id, result }).await;
    }

    fn connection(&mut self, id: &MachineId) -> Result<RemoteConnection, &'static str> {
        if let Some(connection) = self.connections.get(id) {
            return Ok(connection.clone());
        }
        let connection = self
            .client
            .connection(id.as_str())
            .map_err(|_| "unknown_machine")?;
        self.connections.insert(id.clone(), connection.clone());
        Ok(connection)
    }

    fn probe(&mut self, id: &MachineId) {
        if self.probes.len() >= 16 {
            return;
        }
        if let Ok(connection) = self.connection(id) {
            self.probes.spawn(async move {
                drop(connection.open().await);
            });
        }
    }

    async fn publish(&self) {
        let machines = self
            .client
            .machines()
            .into_iter()
            .map(|machine| {
                let id = MachineId::from(machine.machine_id.as_str());
                machine_state(machine, self.connections.get(&id))
            })
            .collect();
        self.emit(PairingEvent::Machines {
            active: self.active.as_ref().map(|(id, _)| id.clone()),
            machines,
        })
        .await;
    }

    fn close_selected(&mut self) {
        if let Some((_, shutdown)) = self.active.take() {
            shutdown.send_replace(true);
        }
    }

    async fn select(&mut self, id: Option<MachineId>) {
        let Some(id) = id else {
            self.close_selected();
            self.emit(PairingEvent::Selected(None)).await;
            return;
        };
        let connection = match self.connection(&id) {
            Ok(connection) => connection,
            Err(error) => return self.error(error).await,
        };
        self.close_selected();
        let (client, inbox, shutdown) = RuntimeClient::attach(
            id.clone(),
            endpoint(connection),
            self.config.runtime.clone(),
        );
        self.active = Some((id.clone(), shutdown));
        self.emit(PairingEvent::Selected(Some(RemoteSession {
            machine: id,
            client,
            inbox,
        })))
        .await;
    }

    async fn control(&mut self, control: Control) {
        match control {
            Control::Begin(id, link) => {
                if let Some(previous) = self.attempt.cancel() {
                    self.attempt(previous, Ok(PairingState::Cancelled)).await;
                }
                let (client, name) = (self.client.clone(), self.device_name.clone());
                let job = self
                    .jobs
                    .spawn(async move { Work::Began(id, client.pair_begin(&link, &name).await) });
                self.attempt = Attempt::Busy(id, job);
                self.attempt(id, Ok(PairingState::Connecting)).await;
            }
            Control::Confirm(id, name) => {
                if !matches!(&self.attempt, Attempt::Comparing(active, _) if *active == id) {
                    return self
                        .attempt(id, Err(PairingError { code: "cancelled" }))
                        .await;
                }
                let Attempt::Comparing(_, attempt) =
                    std::mem::replace(&mut self.attempt, Attempt::Idle)
                else {
                    unreachable!()
                };
                let job = self
                    .jobs
                    .spawn(async move { Work::Finished(id, name, attempt.finish().await) });
                self.attempt = Attempt::Busy(id, job);
                self.attempt(id, Ok(PairingState::WaitingForOwner)).await;
            }
            Control::Cancel(id) => {
                if self.attempt.id() == Some(id) {
                    self.attempt.cancel();
                    self.attempt(id, Ok(PairingState::Cancelled)).await;
                }
            }
            Control::List => self.publish().await,
            Control::Select(id) => {
                self.select(Some(id)).await;
                self.publish().await;
            }
            Control::Rename(id, name) => {
                if validate_name(&name).is_none() {
                    return self.error("invalid_name").await;
                }
                if !self
                    .client
                    .machines()
                    .iter()
                    .any(|m| m.machine_id == id.as_str())
                {
                    return self.error("unknown_machine").await;
                }
                if self.client.rename(id.as_str(), &name).is_err() {
                    self.error("phone_state_unavailable").await;
                }
                self.publish().await;
            }
            Control::Forget(id) => {
                if !self
                    .client
                    .machines()
                    .iter()
                    .any(|m| m.machine_id == id.as_str())
                {
                    return self.error("unknown_machine").await;
                }
                let was_active = self
                    .active
                    .as_ref()
                    .is_some_and(|(active, _)| active == &id);
                if was_active {
                    self.close_selected();
                }
                if let Some(watcher) = self.moments.remove(&id) {
                    watcher.abort();
                }
                self.connections.remove(&id);
                if self.client.forget(id.as_str()).await.is_err() {
                    self.error("phone_state_unavailable").await;
                }
                if was_active {
                    let next = self
                        .client
                        .machines()
                        .first()
                        .map(|m| m.machine_id.clone().into());
                    self.select(next).await;
                }
                self.publish().await;
            }
            Control::Retry(id) => {
                if self.connection(&id).is_ok() {
                    self.probe(&id);
                } else {
                    self.error("unknown_machine").await;
                }
            }
            Control::WatchMoments(id, enabled) => {
                if let Some(watcher) = self.moments.remove(&id) {
                    watcher.abort();
                }
                if !enabled {
                    return;
                }
                let connection = match self.connection(&id) {
                    Ok(connection) => connection,
                    Err(error) => return self.error(error).await,
                };
                let (send, receive) = mpsc::channel(8);
                let watcher = tokio::spawn(async move {
                    let connector = RemoteConnector::new(connection);
                    tokio::select! { _ = send.closed() => {}, _ = watch_moments(&connector, &send) => {} }
                });
                self.moments.insert(id.clone(), watcher.abort_handle());
                self.emit(PairingEvent::Moments {
                    machine: id,
                    inbox: MomentInbox(receive),
                })
                .await;
            }
        }
    }

    async fn finished(&mut self, work: Work) {
        let id = match &work {
            Work::Began(id, _) | Work::Finished(id, _, _) => *id,
        };
        if self.attempt.id() != Some(id) {
            return;
        }
        self.attempt = Attempt::Idle;
        match work {
            Work::Began(_, Ok(attempt)) => {
                let state = PairingState::CompareFingerprint {
                    machine_name: attempt.machine_name.clone(),
                    fingerprint: attempt.fingerprint.clone(),
                };
                self.attempt = Attempt::Comparing(id, Box::new(attempt));
                self.attempt(id, Ok(state)).await;
            }
            Work::Began(_, Err(error)) => self.attempt(id, Err(pair_code(&error, true))).await,
            Work::Finished(_, _, Err(error)) => {
                self.attempt(id, Err(pair_code(&error, false))).await
            }
            Work::Finished(_, name, Ok(mut machine)) => {
                if let Some(name) = validate_name(&name) {
                    if name != machine.name {
                        if self.client.rename(&machine.machine_id, &name).is_err() {
                            self.error("phone_state_unavailable").await;
                        } else {
                            machine.name = name;
                        }
                    }
                }
                let machine_id = MachineId::from(machine.machine_id);
                self.attempt(
                    id,
                    Ok(PairingState::Paired(PairedMachine {
                        id: machine_id.clone(),
                        name: machine.name,
                    })),
                )
                .await;
                if self.active.is_none() {
                    self.select(Some(machine_id)).await;
                } else {
                    self.probe(&machine_id);
                }
                self.publish().await;
            }
        }
    }
}

impl Drop for Registry<'_> {
    fn drop(&mut self) {
        self.close_selected();
        for (_, watcher) in self.moments.drain() {
            watcher.abort();
        }
    }
}

fn pair_code(error: &PairError, begin: bool) -> PairingError {
    let code = match error {
        PairError::InvalidLink(LinkError::UnsupportedVersion(_)) => {
            "unsupported_pairing_link_version"
        }
        PairError::InvalidLink(_) => "invalid_link",
        PairError::IncompatibleVersion(_) => workspace_remote::INCOMPATIBLE_VERSION_CODE,
        PairError::Expired => "expired",
        PairError::Denied => "denied",
        PairError::Cancelled => "cancelled",
        PairError::Unreachable => "unreachable",
        _ if begin => "refused",
        _ => "unreachable",
    };
    PairingError { code }
}

//! Phone-profile connections are opened only from the device's paired registry.
use super::{runtime::Endpoint, ClientInbox, RuntimeClient, RuntimeConfig};
use crate::{
    client::ClientProfile,
    model::{ConnectionInfo, ConnectionPath, ConnectionState, MachineId},
};
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use workspace_client::{Connector, RemoteConnector};
use workspace_remote::{
    Client, ClientConfig, ConnectionState as RemoteState, PathKind, RemoteConnection,
};

const STARTUP_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct RemoteConfig {
    pub(crate) state_dir: PathBuf,
    bind_addrs: Vec<SocketAddr>,
    pub runtime: RuntimeConfig,
}

impl RemoteConfig {
    /// The app supplies its own private state root. Keys/registry remain in
    /// workspace-remote's private subdirectory; no raw host address is accepted.
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            bind_addrs: Vec::new(),
            runtime: RuntimeConfig {
                startup_grace: STARTUP_GRACE,
                ..RuntimeConfig::default()
            },
        }
    }

    /// Set local bind addresses (e.g. loopback for an isolated test). Relay and
    /// peer addresses still come only from the authenticated pairing record.
    pub fn bind_addresses(mut self, addresses: Vec<SocketAddr>) -> Self {
        self.bind_addrs = addresses;
        self
    }

    pub(crate) fn registry(&self) -> Result<Client, &'static str> {
        let mut config = ClientConfig::new(self.state_dir.join("remote"));
        config.bind_addrs = self.bind_addrs.clone();
        Client::new(config).map_err(|_| "phone_state_unavailable")
    }

    /// Read saved identities without opening a network connection. The app
    /// can distinguish an empty registry from one that still needs a choice.
    pub(crate) fn saved_pairs(&self) -> Result<Vec<(MachineId, String)>, &'static str> {
        Ok(self
            .registry()?
            .machines()
            .into_iter()
            .map(|machine| (machine.machine_id.into(), machine.name))
            .collect())
    }

    /// Reopen a known paired machine on its own I/O thread.
    pub fn start(self, machine: MachineId) -> io::Result<RemoteSession> {
        let selected = machine.clone();
        let (client, inbox) = RuntimeClient::spawn(
            machine.clone(),
            ClientProfile::Phone,
            self.runtime.clone(),
            move || {
                let client = self.registry()?;
                let connection = client
                    .connection(selected.as_str())
                    .map_err(|_| "unknown_machine")?;
                let mut endpoint = endpoint(connection.clone());
                // Only this standalone session owns the connection. Controllers
                // can share their connection with probes or moment streams.
                endpoint.shutdown = Some(Box::new(move || {
                    Box::pin(async move {
                        connection.close().await;
                    })
                }));
                Ok(endpoint)
            },
        )?;
        Ok(RemoteSession {
            machine,
            client,
            inbox,
        })
    }
}

/// Keep this handle and its inbox together. On selection change, discard both
/// old halves; queued events retain the old machine and connection generation.
pub struct RemoteSession {
    pub machine: MachineId,
    pub client: RuntimeClient,
    pub inbox: ClientInbox,
}

pub(crate) fn endpoint(connection: RemoteConnection) -> Endpoint {
    let path = connection.clone();
    Endpoint {
        shutdown: None,
        connector: Arc::new(RemoteConnector::new(connection)),
        path: Box::new(move || match *path.state().borrow() {
            RemoteState::Connected { path } => Some(connection_path(path)),
            _ => None,
        }),
    }
}

fn connection_path(path: PathKind) -> ConnectionPath {
    match path {
        PathKind::Direct => ConnectionPath::Direct,
        PathKind::Relay => ConnectionPath::Relay,
        PathKind::Unknown => ConnectionPath::Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMachineState {
    pub id: MachineId,
    pub name: String,
    pub connection: ConnectionInfo,
    pub paired_at_ms: u64,
    pub last_connected_ms: Option<u64>,
}

pub(crate) fn machine_state(
    machine: workspace_remote::Machine,
    remote: Option<&RemoteConnection>,
) -> RemoteMachineState {
    let mut last_connected_ms = machine.last_connected_ms;
    let (state, path, reason) = match remote.map(|r| r.state().borrow().clone()) {
        Some(RemoteState::Connecting) => (ConnectionState::Connecting, None, None),
        Some(RemoteState::Connected { path }) => (
            ConnectionState::Connected,
            Some(connection_path(path)),
            None,
        ),
        Some(RemoteState::Rejected | RemoteState::IncompatibleVersion) => (
            ConnectionState::Unavailable,
            None,
            remote.and_then(|r| RemoteConnector::new(r.clone()).unavailable()),
        ),
        Some(RemoteState::Offline {
            last_connected_ms: last,
        }) => {
            last_connected_ms = last.or(last_connected_ms);
            (ConnectionState::Disconnected, None, None)
        }
        None => (ConnectionState::Disconnected, None, None),
    };
    RemoteMachineState {
        id: machine.machine_id.into(),
        name: machine.name,
        paired_at_ms: machine.paired_at_ms,
        last_connected_ms,
        connection: ConnectionInfo {
            state,
            path,
            reason,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MomentState {
    Connecting,
    Refused,
    Snapshot(Vec<super::Moment>),
}

pub struct MomentInbox(pub(crate) tokio::sync::mpsc::Receiver<MomentState>);

impl MomentInbox {
    pub fn try_recv(&mut self) -> Result<MomentState, crate::client::InboxError> {
        use tokio::sync::mpsc::error::TryRecvError;
        self.0.try_recv().map_err(|error| match error {
            TryRecvError::Empty => crate::client::InboxError::Empty,
            TryRecvError::Disconnected => crate::client::InboxError::Closed,
        })
    }
}

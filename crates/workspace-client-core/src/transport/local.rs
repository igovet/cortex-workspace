//! The Linux bridge may only reach the service's authenticated private socket.
use super::{runtime::Endpoint, RuntimeClient, RuntimeConfig};
use crate::{
    client::{ClientInbox, ClientProfile},
    model::MachineId,
};
use std::{io, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    net::UnixStream,
    process::Command,
    sync::Mutex,
    time::{sleep, timeout, Instant},
};
use workspace_client::{BoxFuture, Connector, Stream};
use workspace_service::{connect, dev_extraction::DevExtraction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPolicy {
    Installed,
    SocketOnly,
    Extracted,
}

#[derive(Clone)]
enum SocketConfig {
    CurrentUser,
    PrivateSocket(PathBuf),
}

#[derive(Clone)]
pub struct LocalConfig {
    socket: SocketConfig,
    pub runtime: RuntimeConfig,
}

impl LocalConfig {
    /// Resolve the compiled channel's socket or a validated Dev extraction on the I/O thread.
    pub fn for_user() -> Self {
        Self {
            socket: SocketConfig::CurrentUser,
            runtime: RuntimeConfig::default(),
        }
    }

    /// A channel-specific client directory, separate from the webview and service state.
    pub fn user_data_dir() -> io::Result<PathBuf> {
        let absolute_env = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|root| root.is_absolute())
        };
        let base = absolute_env("XDG_DATA_HOME")
            .or_else(|| absolute_env("HOME").map(|home| home.join(".local/share")))
            .ok_or_else(|| io::Error::other("client data directory unavailable"))?;
        Ok(workspace_protocol::channel::current()
            .state_dir(&base)
            .join("slint-client"))
    }

    /// The app owns this trusted path. No service is started and no fallback is used.
    pub fn socket_only(socket: PathBuf) -> Self {
        Self {
            socket: SocketConfig::PrivateSocket(socket),
            runtime: RuntimeConfig::default(),
        }
    }

    pub fn start(self, machine: MachineId) -> io::Result<(RuntimeClient, ClientInbox)> {
        RuntimeClient::spawn(machine, ClientProfile::Desktop, self.runtime, move || {
            let (socket, startup) = match self.socket {
                SocketConfig::PrivateSocket(socket) => (socket, StartupPolicy::SocketOnly),
                SocketConfig::CurrentUser => for_user()?,
            };
            let connector = Arc::new(LocalConnector {
                socket,
                startup,
                starting: Mutex::new(()),
            });
            Ok(Endpoint {
                shutdown: None,
                connector,
                path: Box::new(|| None),
            })
        })
    }
}

fn for_user() -> Result<(PathBuf, StartupPolicy), String> {
    if let Some(extraction) = DevExtraction::from_env().map_err(|error| error.to_string())? {
        return Ok((
            extraction.runtime_dir().join("service.sock"),
            StartupPolicy::Extracted,
        ));
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or("service_unavailable")?;
    let socket = workspace_protocol::channel::current()
        .runtime_dir(&base)
        .join("service.sock");
    Ok((socket, StartupPolicy::Installed))
}

pub struct LocalConnector {
    socket: PathBuf,
    startup: StartupPolicy,
    starting: Mutex<()>,
}

impl LocalConnector {
    pub fn socket_only(socket: PathBuf) -> Self {
        Self {
            socket,
            startup: StartupPolicy::SocketOnly,
            starting: Mutex::new(()),
        }
    }

    async fn connection(&self) -> Result<UnixStream, String> {
        let absent = |error: &io::Error| {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
        };
        match connect(&self.socket).await {
            Ok(stream) => return Ok(stream),
            Err(_) if self.startup == StartupPolicy::Extracted => {
                return Err("extracted_dev_service_unavailable".into())
            }
            Err(_) if self.startup == StartupPolicy::SocketOnly => {
                return Err("service_unavailable".into())
            }
            Err(error) if !absent(&error) => return Err("service_unavailable".into()),
            Err(_) => {}
        }
        let _start = self.starting.lock().await;
        match connect(&self.socket).await {
            Ok(stream) => return Ok(stream),
            Err(error) if !absent(&error) => return Err("service_unavailable".into()),
            Err(_) => {}
        }
        start_installed_service().await?;
        let deadline = Instant::now() + workspace_client::bridge::STARTUP_DEADLINE;
        loop {
            match connect(&self.socket).await {
                Ok(stream) => return Ok(stream),
                Err(error) if !absent(&error) => return Err("service_unavailable".into()),
                Err(_) if Instant::now() >= deadline => return Err("service_start_timeout".into()),
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }
}

impl Connector for LocalConnector {
    fn connect(&self) -> BoxFuture<'_, Result<Stream, String>> {
        Box::pin(async move {
            self.connection()
                .await
                .map(|socket| Box::new(socket) as Stream)
        })
    }

    fn unavailable(&self) -> Option<String> {
        (self.startup == StartupPolicy::Extracted)
            .then(|| "extracted_dev_service_unavailable".into())
    }
}

async fn start_installed_service() -> Result<(), String> {
    let unit = &workspace_protocol::channel::current().unit;
    for args in [
        &["--user", "daemon-reload"][..],
        &["--user", "start", "--no-block", unit][..],
    ] {
        let mut child = Command::new("/usr/bin/systemctl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "service_manager_unavailable")?;
        let status = timeout(Duration::from_secs(8), child.wait())
            .await
            .map_err(|_| "service_manager_timeout")?
            .map_err(|_| "service_manager_unavailable")?;
        if !status.success() {
            return Err("service_start_failed".into());
        }
    }
    Ok(())
}

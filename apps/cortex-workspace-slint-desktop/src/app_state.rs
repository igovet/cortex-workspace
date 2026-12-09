//! Native desktop startup does not depend on Slint or a display.
//!
//! The client reaches the Workspace service through `workspace-client-core`: by default
//! the compiled channel's socket in `XDG_RUNTIME_DIR` (or a validated Dev extraction,
//! see `LocalConfig::for_user`), or an explicit private socket ([`Endpoint::socket`]).
//! All network work runs on the bootstrap's own thread; events reach the UI through the
//! dispatch callback.
use std::{io, path::PathBuf};
use workspace_client_core::{
    bootstrap::{Bootstrap, Event},
    transport::LocalConfig,
};

/// Where the client finds its service and keeps its device-local data.
#[derive(Clone, Debug, Default)]
pub struct Endpoint {
    /// A private service socket the caller trusts; no service is started for it.
    pub socket: Option<PathBuf>,
    /// The client data directory; default `LocalConfig::user_data_dir()`.
    pub data_dir: Option<PathBuf>,
}

impl Endpoint {
    pub fn data_dir(&self) -> io::Result<PathBuf> {
        match &self.data_dir {
            Some(dir) => Ok(dir.clone()),
            None => LocalConfig::user_data_dir(),
        }
    }

    fn config(&self) -> LocalConfig {
        match &self.socket {
            Some(socket) => LocalConfig::socket_only(socket.clone()),
            None => LocalConfig::for_user(),
        }
    }
}

pub fn start(dispatch: impl FnMut(Event) + Send + 'static) -> io::Result<Bootstrap> {
    start_at(&Endpoint::default(), dispatch)
}

pub fn start_at(
    endpoint: &Endpoint,
    dispatch: impl FnMut(Event) + Send + 'static,
) -> io::Result<Bootstrap> {
    start_in(endpoint.data_dir()?, endpoint.config(), dispatch)
}

fn start_in(
    data_dir: PathBuf,
    config: LocalConfig,
    dispatch: impl FnMut(Event) + Send + 'static,
) -> io::Result<Bootstrap> {
    Bootstrap::local(data_dir, config, dispatch)
}

#[cfg(test)]
mod tests;

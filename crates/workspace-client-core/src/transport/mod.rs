//! Local and paired remote transports and their background runtime.
pub mod diagnostics;
#[cfg(all(target_os = "linux", feature = "local"))]
mod local;
#[cfg(all(unix, feature = "remote"))]
mod pairing;
#[cfg(all(unix, feature = "remote"))]
mod remote;
mod runtime;
mod scoped_streams;

pub use crate::client::ClientInbox;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use local::{LocalConfig, LocalConnector, StartupPolicy};
#[cfg(all(unix, feature = "remote"))]
pub use pairing::{
    PairedMachine, PairingController, PairingError, PairingEvent, PairingId, PairingInbox,
    PairingState,
};
#[cfg(all(unix, feature = "remote"))]
pub use remote::{MomentInbox, MomentState, RemoteConfig, RemoteMachineState, RemoteSession};
pub use runtime::{RuntimeClient, RuntimeConfig};
#[cfg(all(unix, feature = "remote"))]
pub use scoped_streams::{Moment, MomentKind, MomentTarget};

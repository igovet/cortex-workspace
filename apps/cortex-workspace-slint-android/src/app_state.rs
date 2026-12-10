//! Phone startup does not depend on Android activity or Slint APIs.
use std::io;
use workspace_client_core::{
    bootstrap::{Bootstrap, Event},
    transport::RemoteConfig,
};

pub fn start(
    config: RemoteConfig,
    dispatch: impl FnMut(Event) + Send + 'static,
) -> io::Result<Bootstrap> {
    Bootstrap::paired(config, dispatch)
}

#[cfg(test)]
mod tests;

//! Native desktop startup does not depend on Slint or a display.
use std::{io, path::PathBuf};
use workspace_client_core::{
    bootstrap::{Bootstrap, Event},
    transport::LocalConfig,
};

pub fn start(dispatch: impl FnMut(Event) + Send + 'static) -> io::Result<Bootstrap> {
    start_in(
        LocalConfig::user_data_dir()?,
        LocalConfig::for_user(),
        dispatch,
    )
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

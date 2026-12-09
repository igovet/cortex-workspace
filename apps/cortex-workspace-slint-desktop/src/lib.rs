//! Native Slint desktop client for Cortex Workspace.
//!
//! The library holds what the binary, its tests and the screen-check harness share:
//! the shell frame and its view model ([`shell`]), the client bootstrap
//! ([`app_state`]) and the UI-thread row models ([`row_model`]). The binary
//! (`main.rs`) selects the backend, parses the command line and runs the event loop.

#[cfg(target_os = "linux")]
pub mod app_state;
#[cfg(target_os = "linux")]
pub mod row_model;
pub mod shell;

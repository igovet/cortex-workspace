//! The startup screen and the first view (startup.tsx and workspace.tsx `framed`).
//!
//! Until the first coherent read of the machine there is nothing true to show, so the
//! shell shows the startup screen instead of its frame. The frame is built once the
//! machine reads finished, or as soon as the service turns out to be unreachable (the
//! offline workspace with its band and Retry). Once built it stays: a retry never drops
//! back to the startup screen. A start that takes long says so under the logo; a start
//! whose read failed says so with Try again.

use super::client::ClientIndex;
use workspace_client_core::bootstrap::StartupState;

/// After this long the startup screen says it is loading (`SLOW_MS`).
pub const SLOW_MS: u64 = 2_000;
/// After this long it says the service is still being waited for (`LONG_MS`).
pub const LONG_MS: u64 = 15_000;

pub const LOADING: &str = "Loading workspace…";
pub const STILL_WAITING: &str = "Still waiting for the service. The first start can take longer.";
pub const FAILED: &str = "The workspace could not be loaded.";
pub const TRY_AGAIN: &str = "Try again";

/// How long the startup screen has been up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Waited {
    #[default]
    Briefly,
    Slow,
    Long,
}

impl Waited {
    pub fn after(ms: u64) -> Self {
        if ms >= LONG_MS {
            Self::Long
        } else if ms >= SLOW_MS {
            Self::Slow
        } else {
            Self::Briefly
        }
    }
}

/// What the window shows while it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupView {
    /// The logo alone, with a loading line once the start is slow.
    Starting { line: Option<&'static str> },
    /// The first read failed: the words, the service's reason if any, and Try again.
    Failed { reason: Option<String> },
    /// The frame is built.
    Framed,
}

/// Whether the frame may be built now (`framed` in workspace.tsx, without its stickiness).
pub fn frame_ready(client: &ClientIndex) -> bool {
    client.loaded() || client.unreachable()
}

/// The startup screen for the client state and the time waited. `framed` is sticky and
/// owned by the caller.
pub fn startup_view(client: &ClientIndex, framed: bool, waited: Waited) -> StartupView {
    if framed {
        return StartupView::Framed;
    }
    let paired_issue = matches!(
        client.state(),
        Some(StartupState::Unpaired | StartupState::PairingSelectionRequired)
    );
    if client.has_read_issue() || paired_issue {
        return StartupView::Failed {
            reason: client
                .read_issue()
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned),
        };
    }
    StartupView::Starting {
        line: match waited {
            Waited::Briefly => None,
            Waited::Slow => Some(LOADING),
            Waited::Long => Some(STILL_WAITING),
        },
    }
}

/// The first view inside the frame for a machine without projects (home.tsx).
pub const NO_PROJECTS: &str = "No projects on this machine yet";
pub const NO_PROJECTS_NOTE: &str = "Add a repository to start working here.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::client::Seed;
    use workspace_client_core::{
        bootstrap::Event,
        client::ClientError,
        model::{ConnectionInfo, ConnectionState},
    };

    fn state(state: ConnectionState) -> Event {
        Event::State(StartupState::Connection(ConnectionInfo {
            state,
            reason: None,
            path: None,
        }))
    }

    #[test]
    fn the_wait_turns_slow_after_2_s_and_long_after_15_s() {
        assert_eq!(Waited::after(0), Waited::Briefly);
        assert_eq!(Waited::after(1_999), Waited::Briefly);
        assert_eq!(Waited::after(2_000), Waited::Slow);
        assert_eq!(Waited::after(14_999), Waited::Slow);
        assert_eq!(Waited::after(15_000), Waited::Long);
    }

    #[test]
    fn connecting_shows_the_logo_then_the_loading_lines() {
        let mut client = ClientIndex::new("local", None);
        assert!(!frame_ready(&client));
        assert_eq!(
            startup_view(&client, false, Waited::Briefly),
            StartupView::Starting { line: None }
        );
        client.accept(&state(ConnectionState::Connecting));
        assert!(!frame_ready(&client), "connecting is not yet a view");
        assert_eq!(
            startup_view(&client, false, Waited::Slow),
            StartupView::Starting {
                line: Some(LOADING)
            }
        );
        assert_eq!(
            startup_view(&client, false, Waited::Long),
            StartupView::Starting {
                line: Some(STILL_WAITING)
            }
        );
        client.accept(&state(ConnectionState::Connected));
        assert!(
            !frame_ready(&client),
            "connected, but the machine was not read yet"
        );
    }

    #[test]
    fn the_frame_is_built_after_the_machine_reads_or_when_the_service_is_out_of_reach() {
        let seed = Seed::new("local");
        let mut client = ClientIndex::new("local", None);
        for event in seed.events() {
            client.accept(&event);
        }
        assert!(frame_ready(&client));
        assert_eq!(
            startup_view(&client, true, Waited::Briefly),
            StartupView::Framed
        );

        for lost in [ConnectionState::Disconnected, ConnectionState::Unavailable] {
            let mut client = ClientIndex::new("local", None);
            client.accept(&state(lost));
            assert!(frame_ready(&client), "{lost:?} is the offline workspace");
        }
        let mut client = ClientIndex::new("local", None);
        client.accept(&Event::State(StartupState::Unavailable));
        assert!(frame_ready(&client));
    }

    #[test]
    fn a_failed_first_read_says_so_with_the_reason() {
        let mut client = ClientIndex::new("local", None);
        client.accept(&state(ConnectionState::Connected));
        client.accept(&Event::RequestFailed(ClientError::Refused {
            code: "store_busy".into(),
            message: "The project store is busy.".into(),
        }));
        assert_eq!(
            startup_view(&client, false, Waited::Briefly),
            StartupView::Failed {
                reason: Some("The project store is busy.".into())
            }
        );
        let mut client = ClientIndex::new("local", None);
        client.accept(&Event::RequestFailed(ClientError::Disconnected));
        assert_eq!(
            startup_view(&client, false, Waited::Long),
            StartupView::Failed { reason: None }
        );
    }
}

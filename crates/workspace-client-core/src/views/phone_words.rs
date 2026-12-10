//! Phone connection wording with a caller-provided local clock.
use crate::model::ConnectionPath;
#[cfg(all(unix, feature = "remote"))]
use crate::model::ConnectionState;
use chrono::{DateTime, Datelike, TimeZone, Timelike};

pub const UPDATE_NEEDED: &str = "The computer and this app are different versions. Update the app or the computer so both match.";
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn day(at: &DateTime<impl TimeZone>) -> String {
    format!("{} {}", at.day(), MONTHS[at.month0() as usize])
}

pub fn when(at: &DateTime<impl TimeZone>, now: &DateTime<impl TimeZone>) -> String {
    let clock = format!("{:02}:{:02}", at.hour(), at.minute());
    match now
        .date_naive()
        .signed_duration_since(at.date_naive())
        .num_days()
    {
        0 => format!("today {clock}"),
        1 => format!("yesterday {clock}"),
        _ => format!("{} {clock}", day(at)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneState {
    Connected,
    Rejected,
    UpdateNeeded,
    Connecting,
    Offline,
}

pub fn machine_refusal(state: PhoneState) -> Option<&'static str> {
    match state {
        PhoneState::Rejected => {
            Some("This phone is no longer paired with this machine. Pair it again on the machine.")
        }
        PhoneState::UpdateNeeded => Some(UPDATE_NEEDED),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextTone {
    Ok,
    Muted,
    Faint,
}

impl TextTone {
    pub fn id(self) -> &'static str {
        match self {
            Self::Ok => "st-ok",
            Self::Muted => "muted",
            Self::Faint => "faint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineLine {
    pub text: String,
    pub tone: TextTone,
}

pub fn machine_line(
    state: PhoneState,
    path: Option<ConnectionPath>,
    last_connected: Option<&str>,
) -> MachineLine {
    use {PhoneState::*, TextTone::*};
    let (text, tone) = match state {
        Connected => match path {
            Some(ConnectionPath::Direct) => ("Connected · direct".into(), Ok),
            Some(ConnectionPath::Relay) => ("Connected · through relay".into(), Muted),
            _ => ("Connected".into(), Ok),
        },
        Rejected => ("Not paired".into(), Muted),
        UpdateNeeded => ("Update needed".into(), Muted),
        Connecting => ("Connecting…".into(), Muted),
        Offline => (
            last_connected.map_or_else(
                || "Offline".into(),
                |at| format!("Offline · last connected {at}"),
            ),
            Faint,
        ),
    };
    MachineLine { text, tone }
}

#[cfg(all(unix, feature = "remote"))]
pub fn remote_state(machine: &crate::transport::RemoteMachineState) -> PhoneState {
    use PhoneState::*;
    match machine.connection.state {
        ConnectionState::Connecting => Connecting,
        ConnectionState::Connected => Connected,
        ConnectionState::Unavailable => match machine.connection.reason.as_deref() {
            Some(
                "This phone is no longer paired with this machine. Pair it again on the machine.",
            ) => Rejected,
            Some(UPDATE_NEEDED) => UpdateNeeded,
            _ => Offline,
        },
        ConnectionState::Disconnected => Offline,
    }
}

#[cfg(all(unix, feature = "remote"))]
pub fn remote_line(
    machine: &crate::transport::RemoteMachineState,
    now: &DateTime<impl TimeZone>,
) -> MachineLine {
    let last = machine
        .last_connected_ms
        .and_then(|ms| i64::try_from(ms).ok())
        .and_then(|ms| now.timezone().timestamp_millis_opt(ms).single())
        .map(|at| when(&at, now));
    machine_line(
        remote_state(machine),
        machine.connection.path,
        last.as_deref(),
    )
}

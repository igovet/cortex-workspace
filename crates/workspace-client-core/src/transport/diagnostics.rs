//! Evidence for a stalled app loop. This does not infer a transport disconnect.
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

pub const PROBE_EVERY: Duration = Duration::from_secs(1);
pub const STALL_AFTER: Duration = Duration::from_secs(2);
const NAMES: usize = 32;

#[derive(Default)]
pub struct Traffic {
    requests: Mutex<BTreeMap<&'static str, u64>>,
    events: AtomicU64,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrafficSnapshot {
    pub requests: BTreeMap<&'static str, u64>,
    pub events: u64,
}

impl Traffic {
    // All names are compile-time operation names from dispatch, never request fields.
    pub(crate) fn request(&self, name: &'static str) {
        let mut requests = self.requests.lock().expect("traffic counters");
        let name = if name != "other"
            && (requests.len() - usize::from(requests.contains_key("other")) < NAMES
                || requests.contains_key(name))
        {
            name
        } else {
            "other"
        };
        let count = requests.entry(name).or_default();
        *count = count.saturating_add(1);
    }

    pub(crate) fn event(&self) {
        self.events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take(&self) -> TrafficSnapshot {
        TrafficSnapshot {
            requests: std::mem::take(&mut *self.requests.lock().expect("traffic counters")),
            events: self.events.swap(0, Ordering::Relaxed),
        }
    }
}

/// The app schedules its own main-loop callback and retains this probe until it runs.
pub struct StallProbe {
    sent: Instant,
    reported: bool,
}

impl StallProbe {
    pub fn new(sent: Instant) -> Self {
        Self {
            sent,
            reported: false,
        }
    }

    /// One stall line at most, while the callback is still waiting.
    pub fn waiting(&mut self, now: Instant, traffic: &Traffic) -> Option<StallEvidence> {
        let waited = now.saturating_duration_since(self.sent);
        if waited <= STALL_AFTER || self.reported {
            return None;
        }
        self.reported = true;
        Some(StallEvidence::new(
            StallEvent::MainThreadStall,
            waited,
            traffic,
        ))
    }

    /// One recovery line for a probe whose stall was reported.
    pub fn acknowledged(self, now: Instant, traffic: &Traffic) -> Option<StallEvidence> {
        self.reported.then(|| {
            StallEvidence::new(
                StallEvent::MainThreadRecovered,
                now.saturating_duration_since(self.sent),
                traffic,
            )
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StallEvent {
    MainThreadStall,
    MainThreadRecovered,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StallEvidence {
    pub event: StallEvent,
    pub waited_ms: u64,
    pub traffic: TrafficSnapshot,
}

impl StallEvidence {
    fn new(event: StallEvent, waited: Duration, traffic: &Traffic) -> Self {
        Self {
            event,
            waited_ms: waited.as_millis().try_into().unwrap_or(u64::MAX),
            traffic: traffic.take(),
        }
    }
}

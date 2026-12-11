//! Progress and bounds of the service's orderly stop (SIGTERM, SIGINT or `service.stop`).
//!
//! Every stage writes one line to the service log (`workspace-service: shutdown
//! stage=<name> outcome=<done|bound_reached|...> stage_ms=<n> elapsed_ms=<n>`), so a slow
//! stop names the stage that held it. Each stage has its own budget and the whole stop
//! stays inside [`STOP_BOUND`]; after it the async runtime is released within
//! [`RELEASE_BOUND`], and a watchdog thread ends the process at [`FORCED_EXIT`] should
//! anything block a runtime thread. All three stay below the units' `TimeoutStopSec=30s`,
//! so the process ends by itself and never waits for systemd's SIGKILL. Work a bound cuts
//! short is left to the next start, which recovers it from the store.
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The orderly stop, from the termination signal to the settled service.
pub const STOP_BOUND: Duration = Duration::from_secs(20);
/// Releasing the async runtime after the stop. Blocking threads still running then (a
/// stalled filesystem read, a child wait) are abandoned with the process.
pub const RELEASE_BOUND: Duration = Duration::from_secs(2);
/// Last resort, measured from the stop's start: the process exits by itself even when a
/// stage blocked every runtime thread, still before the unit's 30-second stop timeout.
pub const FORCED_EXIT: Duration = Duration::from_secs(25);
/// Kept log lines (the stop has about a dozen stages plus one line per project).
const KEPT_LINES: usize = 256;

#[derive(Default)]
pub struct Progress {
    started: Mutex<Option<Instant>>,
    stage: Mutex<&'static str>,
    lines: Mutex<Vec<String>>,
}

impl Progress {
    /// Starts the stop clock once; later calls keep the first start.
    pub fn begin(&self) {
        let mut started = self.started.lock().unwrap();
        if started.is_none() {
            *started = Some(Instant::now());
            drop(started);
            self.note("begin", "started", Duration::ZERO);
        }
    }

    /// Whether a stop began.
    pub fn begun(&self) -> bool {
        self.started.lock().unwrap().is_some()
    }

    pub fn elapsed(&self) -> Duration {
        self.started
            .lock()
            .unwrap()
            .map_or(Duration::ZERO, |at| at.elapsed())
    }

    /// What is left of [`STOP_BOUND`].
    pub fn remaining(&self) -> Duration {
        STOP_BOUND.saturating_sub(self.elapsed())
    }

    /// `budget`, clipped to what is left of the whole stop.
    pub fn within(&self, budget: Duration) -> Duration {
        budget.min(self.remaining())
    }

    /// The stage running now (`begin` before the first stage).
    pub fn current(&self) -> &'static str {
        *self.stage.lock().unwrap()
    }

    /// Runs one stage under its own budget and logs how it ended. `None` when the budget
    /// ended first; the stage's future is dropped then.
    pub async fn stage<T>(
        &self,
        name: &'static str,
        budget: Duration,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        *self.stage.lock().unwrap() = name;
        let at = Instant::now();
        let result = tokio::time::timeout(budget, work).await.ok();
        let outcome = if result.is_some() {
            "done"
        } else {
            "bound_reached"
        };
        self.note(name, outcome, at.elapsed());
        result
    }

    /// Logs one stage line.
    pub fn note(&self, name: &'static str, outcome: &str, took: Duration) {
        *self.stage.lock().unwrap() = name;
        self.log(format!(
            "shutdown stage={name} outcome={outcome} stage_ms={} elapsed_ms={}",
            took.as_millis(),
            self.elapsed().as_millis()
        ));
    }

    /// Logs a stage detail line (`shutdown stage=<current> <detail>`).
    pub fn detail(&self, detail: &str) {
        self.log(format!(
            "shutdown stage={} {detail} elapsed_ms={}",
            self.current(),
            self.elapsed().as_millis()
        ));
    }

    fn log(&self, line: String) {
        eprintln!("workspace-service: {line}");
        let mut lines = self.lines.lock().unwrap();
        if lines.len() < KEPT_LINES {
            lines.push(line);
        }
    }

    /// The lines logged so far.
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

/// Arms the last-resort exit: [`FORCED_EXIT`] after the stop began, the process logs the
/// stage that still holds it and exits with status 1. A plain thread, so it fires even
/// when every async runtime thread is blocked.
pub fn arm_forced_exit(progress: Arc<Progress>) {
    progress.begin();
    let _ = std::thread::Builder::new()
        .name("shutdown-watchdog".into())
        .spawn(move || {
            std::thread::sleep(FORCED_EXIT.saturating_sub(progress.elapsed()));
            progress.note(progress.current(), "forced_exit", Duration::ZERO);
            std::process::exit(1);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stage_past_its_budget_is_logged_and_dropped() {
        let progress = Progress::default();
        progress.begin();
        assert_eq!(
            progress
                .stage("quick", Duration::from_secs(1), async { 7 })
                .await,
            Some(7)
        );
        let started = Instant::now();
        let held = progress
            .stage(
                "held",
                Duration::from_millis(50),
                std::future::pending::<()>(),
            )
            .await;
        assert!(held.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        let lines = progress.lines();
        assert!(lines[0].starts_with("shutdown stage=begin outcome=started"));
        assert!(lines[1].starts_with("shutdown stage=quick outcome=done stage_ms="));
        assert!(lines[2].starts_with("shutdown stage=held outcome=bound_reached stage_ms="));
        assert!(lines.iter().all(|l| l.contains(" elapsed_ms=")));
        assert_eq!(progress.current(), "held");
    }

    #[test]
    fn budgets_are_clipped_to_the_whole_stop() {
        let progress = Progress::default();
        // Not begun: the whole bound is left.
        assert_eq!(progress.remaining(), STOP_BOUND);
        progress.begin();
        assert!(progress.within(Duration::from_secs(60)) <= STOP_BOUND);
        assert!(progress.within(Duration::from_millis(1)) <= Duration::from_millis(1));
        assert!(STOP_BOUND + RELEASE_BOUND < FORCED_EXIT);
    }

    /// Both shipped units give the process more time than its own last-resort exit, and
    /// signal the whole unit cgroup.
    #[test]
    fn the_units_stop_timeout_exceeds_the_forced_exit() {
        let units =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/systemd/user");
        for unit in ["cortex-workspace.service", "cortex-workspace-dev.service"] {
            let text = std::fs::read_to_string(units.join(unit)).unwrap();
            let seconds: u64 = text
                .lines()
                .find_map(|l| l.strip_prefix("TimeoutStopSec="))
                .and_then(|v| v.trim().strip_suffix('s'))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{unit}: no TimeoutStopSec in seconds"));
            assert!(
                FORCED_EXIT + Duration::from_secs(3) <= Duration::from_secs(seconds),
                "{unit}: TimeoutStopSec={seconds}s leaves no margin over the forced exit"
            );
            assert!(
                text.lines().any(|l| l == "KillMode=control-group"),
                "{unit}"
            );
        }
    }
}

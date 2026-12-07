//! Background renewal of the authenticated plan and credit evidence that routing
//! reads.
//!
//! Plan windows and the provider's credit state reach routing through the private
//! usage cache that the free authenticated reads
//! (`config_read_model::usage_refresh`) write. Credit evidence is judged by its age:
//! older than
//! [`CREDITS_MAX_AGE_SECONDS`](crate::config_read_model::usage_refresh::CREDITS_MAX_AGE_SECONDS)
//! (900 s) it is unknown and never covers an exhausted plan.
//!
//! # Decisions and projections only read the cache
//!
//! No routing decision (coordinator Auto and escalation, worker and review
//! dispatch, sprint routes, the recommendation menu, the held-route health check,
//! auxiliary short-text routes) and no projection (loaders, listings, the auth
//! views, the Settings read and the validation of a Settings save) waits for a
//! provider or reads one. They use the cache as it is: evidence that has outlived its
//! lifetime counts as unknown and so is not covered, which keeps the existing
//! exhaustion behavior (nothing is assumed). Renewal happens only here, in the
//! background, and never inside a decision.
//!
//! # The background pass
//!
//! The Workspace service binds its reader at start ([`bind_service`]); that also
//! starts a ticker that asks for a pass every [`TICK`] (60 s), so evidence is
//! renewed without any decision or Settings read. Every load of a resolver and every
//! Settings read asks for a pass as well ([`request`]). A request returns at once. At
//! most one pass per state root runs at a time and two start at least
//! [`PASS_FLOOR_SECONDS`] apart however many requests arrive, so there is no refresh
//! storm. A pass walks the connections one after another, Codex first, and reads
//! each at most once per five minutes
//! ([`REFRESH_AFTER_SECONDS`](crate::config_read_model::usage_refresh::REFRESH_AFTER_SECONDS)),
//! failures included, under that connection's own lock and probe
//! (`usage_refresh::refresh_clocked`): the cadence is judged again on a fresh clock
//! once the lock is held, so a peer's probe that completed meanwhile costs no
//! second provider read. A pass stops starting reads after [`PASS_BUDGET`] or when
//! it is told to stop.
//!
//! The cadence (five minutes) is a third of the credit lifetime (15 minutes): a
//! healthy Workspace reads each connection about three times before its credit
//! evidence expires, even when the first attempt fails, so a covered route is not
//! excluded in steady state. Only a cold start with aged evidence, a stopped
//! service, a failing provider or a missing CLI leaves evidence expired, and then
//! routing excludes the route exactly as it does without credits.
//!
//! A state root with no renewer (an embedder that never binds one, such as the
//! standalone ACP stdio agent) is never renewed and keeps reading whatever the
//! Workspace service last wrote. Tests bind their own [`Renewer`].
use super::RouteEnvironment;
use cortex_core::CoreResult;
use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};

/// Shortest time between the starts of two passes of one state root, however often
/// they are requested.
pub const PASS_FLOOR_SECONDS: f64 = 15.0;
/// Longest a pass keeps starting reads: connections left over wait for the next pass.
pub const PASS_BUDGET: Duration = Duration::from_secs(60);
/// How often the Workspace service asks for a pass on its own, without any decision.
pub const TICK: Duration = Duration::from_secs(60);
/// Environment switch of all background authenticated reads.
pub const OFF: &str = "CORTEX_WORKSPACE_USAGE_REFRESH";

/// How the verified native CLI of an engine (`codex-acp` or `claude-agent-acp`) is
/// found: the qualified adapter's own executable, `None` when there is none.
pub type Locate = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// One state root's authenticated reader.
pub trait Renewer: Send + Sync {
    /// The renewer's clock, in seconds since the epoch. It paces passes (the pass
    /// floor); the age of observations is always judged on the system clock.
    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }
    /// The connections it can read, in the order a pass reads them (Codex first).
    fn connections(&self) -> Vec<String>;
    /// Whether `id` is due for a read: not checked within the refresh cadence, which
    /// includes a failed or omitted read (the backoff).
    fn due(&self, id: &str) -> bool;
    /// One read of connection `id`. It must go through
    /// `usage_refresh::refresh_clocked` (cadence, per-connection lock, probe), return
    /// within one read's bound and start nothing once `stop` is set.
    fn read(&self, id: &str, stop: &AtomicBool);
}

struct Slot {
    renewer: Arc<dyn Renewer>,
    stop: Arc<AtomicBool>,
    generation: u64,
    running: bool,
    started: Option<f64>,
}
#[derive(Default)]
struct Table {
    slots: BTreeMap<PathBuf, Slot>,
    generation: u64,
}
fn shared() -> &'static (Mutex<Table>, Condvar) {
    static TABLE: OnceLock<(Mutex<Table>, Condvar)> = OnceLock::new();
    TABLE.get_or_init(Default::default)
}
fn table() -> MutexGuard<'static, Table> {
    shared().0.lock().unwrap_or_else(|e| e.into_inner())
}
thread_local! {
    /// A reader never asks for a pass (its own reads may load a resolver).
    static IN_PASS: Cell<bool> = const { Cell::new(false) };
}

fn disabled() -> bool {
    std::env::var(OFF).is_ok_and(|v| matches!(v.trim(), "off" | "0" | "false" | "no"))
}

/// Whether a pass starts, given whether one runs and the seconds since the last one
/// started (a clock that went backwards counts as due).
pub fn pass_due(running: bool, since_start: Option<f64>) -> bool {
    !running && since_start.is_none_or(|d| !(0.0..PASS_FLOOR_SECONDS).contains(&d))
}

/// Bind (or replace) the renewer of one state root. A pass still running for the
/// replaced renewer is told to stop.
pub fn bind(state: &Path, renewer: Arc<dyn Renewer>) {
    insert(&mut table(), state, renewer);
    shared().1.notify_all();
}
fn insert(t: &mut Table, state: &Path, renewer: Arc<dyn Renewer>) -> u64 {
    t.generation += 1;
    let generation = t.generation;
    if let Some(old) = t.slots.insert(
        state.to_owned(),
        Slot {
            renewer,
            stop: Arc::new(AtomicBool::new(false)),
            generation,
            running: false,
            started: None,
        },
    ) {
        old.stop.store(true, Ordering::SeqCst);
    }
    generation
}

/// Bind the renewer of one state root unless it already has one.
pub(crate) fn bind_if_absent(state: &Path, make: impl FnOnce() -> Arc<dyn Renewer>) {
    let mut t = table();
    if !t.slots.contains_key(state) {
        insert(&mut t, state, make());
    }
}

/// End the renewal of one state root: no pass starts, a running one stops starting
/// reads, an in-flight read is told to end its child and the ticker ends. Returns at
/// once.
pub fn unbind(state: &Path) {
    if let Some(slot) = table().slots.remove(state) {
        slot.stop.store(true, Ordering::SeqCst);
    }
    shared().1.notify_all();
}

/// Bind the service's own authenticated reads (the verified native CLIs, the
/// owner's real account directories) for the workspace state root and start its
/// ticker (a pass at once, then one request every [`TICK`]). Returns the state root,
/// which [`unbind`] ends at shutdown.
pub fn bind_service(config: &crate::Config) -> CoreResult<PathBuf> {
    let environment = RouteEnvironment::for_workspace(config)?;
    let generation = {
        let mut t = table();
        insert(
            &mut t,
            &environment.state,
            crate::machine::usage_refresh::service_renewer(config, &environment),
        )
    };
    shared().1.notify_all();
    start_ticker(&environment.state, generation, TICK);
    Ok(environment.state)
}

/// Ask for a pass of `state` now and again every `tick`, for as long as the renewer
/// bound as `generation` is the one bound and has not been ended.
fn start_ticker(state: &Path, generation: u64, tick: Duration) {
    let state = state.to_owned();
    // A failed spawn leaves the demand-driven requests (loads, Settings reads).
    let _ = std::thread::Builder::new()
        .name("credit-renewal-tick".into())
        .spawn(move || loop {
            request_as(&state, Some(generation));
            if !sleep_while_bound(&state, generation, tick) {
                return;
            }
        });
}
/// Wait `tick`; `false` as soon as the renewal of `state` is replaced or ended.
fn sleep_while_bound(state: &Path, generation: u64, tick: Duration) -> bool {
    let deadline = Instant::now() + tick;
    let (lock, done) = shared();
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let bound = guard
            .slots
            .get(state)
            .is_some_and(|s| s.generation == generation && !s.stop.load(Ordering::SeqCst));
        if !bound {
            return false;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        guard = done
            .wait_timeout(guard, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Whether a pass of `state` is running now.
pub fn running(state: &Path) -> bool {
    table().slots.get(state).is_some_and(|s| s.running)
}

fn finish(state: &Path, generation: u64) {
    if let Some(slot) = table().slots.get_mut(state) {
        if slot.generation == generation {
            slot.running = false;
        }
    }
    shared().1.notify_all();
}

/// One background pass: every connection that is due, one after another.
fn run_pass(renewer: &dyn Renewer, stop: &AtomicBool) {
    let deadline = Instant::now() + PASS_BUDGET;
    for id in renewer.connections() {
        if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return;
        }
        if renewer.due(&id) {
            renewer.read(&id, stop);
        }
    }
}

/// Ask for one background pass of `state`. Returns at once; `true` when this call
/// started one (`false` when none is bound, one runs, or one started less than
/// [`PASS_FLOOR_SECONDS`] ago).
pub fn request(state: &Path) -> bool {
    request_as(state, None)
}
/// [`request`] for the renewer bound as `only` (any renewer when `None`): a ticker
/// never starts a pass of a renewer that replaced its own.
fn request_as(state: &Path, only: Option<u64>) -> bool {
    if disabled() || IN_PASS.with(Cell::get) {
        return false;
    }
    let (renewer, stop, generation) = {
        let mut t = table();
        let Some(slot) = t
            .slots
            .get_mut(state)
            .filter(|s| only.is_none_or(|g| g == s.generation))
        else {
            return false;
        };
        let now = slot.renewer.now();
        if slot.stop.load(Ordering::SeqCst)
            || !pass_due(slot.running, slot.started.map(|s| now - s))
        {
            return false;
        }
        slot.running = true;
        slot.started = Some(now);
        (slot.renewer.clone(), slot.stop.clone(), slot.generation)
    };
    let key = state.to_owned();
    let spawned = std::thread::Builder::new()
        .name("credit-renewal".into())
        .spawn({
            let key = key.clone();
            move || {
                IN_PASS.with(|flag| flag.set(true));
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_pass(&*renewer, &stop)
                }));
                finish(&key, generation);
            }
        });
    if spawned.is_err() {
        finish(&key, generation);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A reader on a clock the test moves: every `now()` is a full pass floor later.
    #[derive(Default)]
    struct Counting {
        clock: Mutex<f64>,
        reads: AtomicUsize,
    }
    const ID: &str = "cn_0123456789ab";
    impl Renewer for Counting {
        fn now(&self) -> f64 {
            let mut clock = self.clock.lock().unwrap();
            *clock += PASS_FLOOR_SECONDS;
            *clock
        }
        fn connections(&self) -> Vec<String> {
            vec![ID.into()]
        }
        fn due(&self, _: &str) -> bool {
            true
        }
        fn read(&self, _: &str, _: &AtomicBool) {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn wait_for(what: &str, ok: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < limit, "timed out waiting for {what}");
            std::thread::sleep(ms(10));
        }
    }

    /// The service's ticker renews without any decision or Settings read: a pass at
    /// once and another every tick, until the renewal ends, and then nothing more.
    #[test]
    fn the_ticker_renews_without_a_decision_and_ends_with_the_renewal() {
        let state =
            std::env::temp_dir().join(format!("credit-renewal-tick-{}", std::process::id()));
        let renewer = Arc::new(Counting::default());
        let generation = {
            let mut t = table();
            insert(&mut t, &state, renewer.clone())
        };
        start_ticker(&state, generation, ms(30));
        wait_for("three reads from the ticker", || {
            renewer.reads.load(Ordering::SeqCst) >= 3
        });
        unbind(&state);
        wait_for("the last pass", || !running(&state));
        std::thread::sleep(ms(150));
        let settled = renewer.reads.load(Ordering::SeqCst);
        std::thread::sleep(ms(150));
        assert_eq!(
            renewer.reads.load(Ordering::SeqCst),
            settled,
            "the ticker stopped with the renewal"
        );
    }

    /// A replaced renewer ends the ticker of the one it replaced.
    #[test]
    fn a_replaced_renewal_ends_the_ticker_of_the_old_one() {
        let state =
            std::env::temp_dir().join(format!("credit-renewal-replace-{}", std::process::id()));
        let old = Arc::new(Counting::default());
        let generation = {
            let mut t = table();
            insert(&mut t, &state, old.clone())
        };
        start_ticker(&state, generation, ms(30));
        wait_for("a first read", || old.reads.load(Ordering::SeqCst) >= 1);
        let new = Arc::new(Counting::default());
        bind(&state, new.clone());
        wait_for("the old pass", || !running(&state));
        let settled = old.reads.load(Ordering::SeqCst);
        std::thread::sleep(ms(200));
        assert_eq!(old.reads.load(Ordering::SeqCst), settled);
        assert_eq!(
            new.reads.load(Ordering::SeqCst),
            0,
            "the new renewer has no ticker"
        );
        unbind(&state);
    }

    #[test]
    fn a_pass_starts_only_when_none_runs_and_the_floor_has_passed() {
        assert!(pass_due(false, None));
        assert!(!pass_due(true, None));
        assert!(!pass_due(true, Some(PASS_FLOOR_SECONDS * 10.0)));
        assert!(!pass_due(false, Some(PASS_FLOOR_SECONDS - 0.001)));
        assert!(pass_due(false, Some(PASS_FLOOR_SECONDS)));
        // A clock that went backwards is not a reason to wait for it.
        assert!(pass_due(false, Some(-5.0)));
    }
}

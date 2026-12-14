//! Owner-set session slots and request rate per provider and model.
//!
//! Settings (`model-availability.json`, see [`crate::native_routes::availability`])
//! may give a provider or a model `maxSlots` (the most model sessions open at once)
//! and `rpm` (the most model requests a minute). Both default to unlimited: with no
//! such value nothing here ever waits.
//!
//! * A **session** is every engine session the service starts: a coordinator, a
//!   worker, a hand-off or recovery session, a side chat or an auxiliary short
//!   text. It holds one slot from admission until its [`SessionSlot`] is dropped.
//!   A session counts once against the engine rule, the provider rule and the
//!   model rule that carry a `maxSlots`.
//! * A **request** is one prompt sent to the model. It takes one entry of the
//!   target's sliding 60-second window.
//!
//! A full target never fails the session or request: it waits (a task worker
//! shows the existing "waiting for engine capacity" state with the reason
//! `provider_slot_limit` or `provider_rpm_limit`) and is woken when a slot is
//! released or the window frees. The limiter is process-wide, so every task and
//! project of this service shares the same counts.
mod auto;

use crate::native_routes::{
    availability::{self, provider_key, Limits},
    RouteEnvironment,
};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const WINDOW: Duration = Duration::from_secs(60);
/// A waiter re-evaluates at least this often, in case a settings edit raised a limit.
const RECHECK: Duration = Duration::from_secs(5);
pub(crate) const SLOT_REASON: &str = "provider_slot_limit";
pub(crate) const RPM_REASON: &str = "provider_rpm_limit";

#[derive(Default)]
struct Key {
    active: u32,
    waiting: u32,
    requests: VecDeque<Instant>,
    limits: Limits,
}

/// Why a try did not admit, and when the rate window next frees.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Blocked {
    Slots,
    Rate(Duration),
}

#[derive(Default)]
pub(crate) struct Limiter {
    keys: Mutex<BTreeMap<String, Key>>,
    changed: Notify,
}

/// A pending admission can be dropped by a timeout or cancellation at any await.
pub(crate) struct Waiting {
    limiter: Arc<Limiter>,
    limits: Vec<(String, Limits)>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.limiter.waiting(&self.limits, -1);
    }
}

/// One held session slot. Dropping it frees the slot on every key it counted.
pub(crate) struct SessionSlot {
    limiter: Arc<Limiter>,
    keys: Vec<String>,
}
impl Drop for SessionSlot {
    fn drop(&mut self) {
        let mut map = self.limiter.keys.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            if let Some(k) = map.get_mut(key) {
                k.active = k.active.saturating_sub(1);
            }
        }
        drop(map);
        self.limiter.changed.notify_waiters();
    }
}

impl Limiter {
    fn map(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Key>> {
        self.keys.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take one slot on every limited key, or change nothing and say why not.
    pub(crate) fn try_session(
        self: &Arc<Self>,
        limits: &[(String, Limits)],
    ) -> Result<SessionSlot, Blocked> {
        let mut map = self.map();
        for (key, l) in limits {
            let entry = map.entry(key.clone()).or_default();
            entry.limits = *l;
            if l.max_slots.is_some_and(|max| entry.active >= max) {
                return Err(Blocked::Slots);
            }
        }
        let mut keys = Vec::new();
        // Every key is counted, limited or not: the in-flight count of an unlimited
        // provider is what a learned ceiling is measured from.
        for (key, _) in limits {
            map.get_mut(key).unwrap().active += 1;
            keys.push(key.clone());
        }
        Ok(SessionSlot {
            limiter: self.clone(),
            keys,
        })
    }

    /// Take one request on every key with an `rpm`, or change nothing and say when
    /// the oldest entry leaves the window.
    pub(crate) fn try_request(
        &self,
        limits: &[(String, Limits)],
        now: Instant,
    ) -> Result<(), Blocked> {
        let mut map = self.map();
        let mut wait: Option<Duration> = None;
        for (key, l) in limits {
            let entry = map.entry(key.clone()).or_default();
            entry.limits = *l;
            while entry
                .requests
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= WINDOW)
            {
                entry.requests.pop_front();
            }
            let Some(rpm) = l.rpm else { continue };
            if entry.requests.len() >= rpm as usize {
                let free = entry.requests.front().map_or(WINDOW, |at| {
                    WINDOW.saturating_sub(now.saturating_duration_since(*at))
                });
                wait = Some(wait.map_or(free, |w| w.max(free)));
            }
        }
        if let Some(wait) = wait {
            return Err(Blocked::Rate(wait.max(Duration::from_millis(10))));
        }
        for (key, _) in limits {
            map.get_mut(key).unwrap().requests.push_back(now);
        }
        Ok(())
    }

    /// Sessions open and requests in the last minute on one key.
    pub(crate) fn usage(&self, key: &str) -> (u32, u32) {
        let now = tokio::time::Instant::now().into_std();
        self.map().get(key).map_or((0, 0), |k| {
            let recent = k
                .requests
                .iter()
                .filter(|at| now.saturating_duration_since(**at) < WINDOW)
                .count();
            (k.active, recent as u32)
        })
    }

    fn waiting(&self, limits: &[(String, Limits)], delta: i32) {
        let mut map = self.map();
        for (key, _) in limits {
            let entry = map.entry(key.clone()).or_default();
            entry.waiting = entry.waiting.saturating_add_signed(delta);
        }
    }

    pub(crate) fn count_wait(self: &Arc<Self>, limits: Vec<(String, Limits)>) -> Waiting {
        self.waiting(&limits, 1);
        Waiting {
            limiter: self.clone(),
            limits,
        }
    }

    pub(crate) fn released(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// Wait for a session slot. `limits` is re-read each pass so an owner edit
    /// takes effect for waiters; `watch` returns an error to stop waiting, and
    /// `on_wait` is called once with the reason when the first wait begins.
    pub(crate) async fn session(
        self: &Arc<Self>,
        limits: impl Fn() -> CoreResult<Vec<(String, Limits)>>,
        watch: impl Fn() -> Option<CoreError>,
        mut on_wait: impl FnMut(&'static str),
    ) -> CoreResult<SessionSlot> {
        let mut counted = None;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(error) = watch() {
                break Err(error);
            }
            let current = limits()?;
            match self.try_session(&current) {
                Ok(slot) => break Ok(slot),
                Err(_) => {
                    if counted.is_none() {
                        on_wait(SLOT_REASON);
                        counted = Some(self.count_wait(current));
                    }
                }
            }
            tokio::select! {
                () = &mut changed => {}
                () = tokio::time::sleep(RECHECK) => {}
            }
        }
    }

    /// Wait for one request entry on the target's rate window.
    pub(crate) async fn request(
        self: &Arc<Self>,
        limits: impl Fn() -> CoreResult<Vec<(String, Limits)>>,
        watch: impl Fn() -> Option<CoreError>,
        mut on_wait: impl FnMut(&'static str),
    ) -> CoreResult<()> {
        let mut counted = None;
        loop {
            if let Some(error) = watch() {
                break Err(error);
            }
            let current = limits()?;
            match self.try_request(&current, tokio::time::Instant::now().into_std()) {
                Ok(()) => break Ok(()),
                Err(Blocked::Rate(wait)) => {
                    if counted.is_none() {
                        on_wait(RPM_REASON);
                        counted = Some(self.count_wait(current));
                    }
                    tokio::time::sleep(wait.min(RECHECK)).await;
                }
                Err(Blocked::Slots) => unreachable!("requests never wait for slots"),
            }
        }
    }

    /// Live counts for Settings: every limited key with its use, waiters and limits.
    pub(crate) fn snapshot(&self) -> Vec<Value> {
        let now = tokio::time::Instant::now().into_std();
        self.map()
            .iter()
            .filter(|(_, k)| !k.limits.is_unlimited())
            .map(|(key, k)| {
                let recent = k
                    .requests
                    .iter()
                    .filter(|at| now.saturating_duration_since(**at) < WINDOW)
                    .count();
                json!({
                    "key": key, "active": k.active, "waiting": k.waiting,
                    "maxSlots": k.limits.max_slots, "rpm": k.limits.rpm, "requestsLastMinute": recent,
                })
            })
            .collect()
    }
}

/// One machine's slot state, owned by the environment (its home folder) a session
/// launched under: its settings, its limiter, what it learned and where each limit
/// came from. Environments of one process (tests, a second service) never share it.
#[derive(Default)]
struct Machine {
    environment: Option<RouteEnvironment>,
    limiter: Arc<Limiter>,
    sources: BTreeMap<String, Sources>,
}

static MACHINES: Mutex<BTreeMap<std::path::PathBuf, Machine>> = Mutex::new(BTreeMap::new());

fn machine<R>(home: &Path, f: impl FnOnce(&mut Machine) -> R) -> R {
    let mut all = MACHINES.lock().unwrap_or_else(|e| e.into_inner());
    f(all.entry(home.to_path_buf()).or_default())
}

/// The limiter of the machine whose sessions launch with `home`.
pub(crate) fn limiter_of(home: &Path) -> Arc<Limiter> {
    machine(home, |m| m.limiter.clone())
}

fn environment_of(home: &Path) -> Option<RouteEnvironment> {
    machine(home, |m| m.environment.clone())
}

/// Remember where this machine's settings live. Called when a session route is
/// resolved; until then (and for a launch of any other home) nothing is limited.
pub(crate) fn register(environment: &RouteEnvironment) {
    machine(&environment.home, |m| {
        m.environment = Some(environment.clone())
    });
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Where the effective slot and rate values of one provider key came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Sources {
    slots: Option<String>,
    rpm: Option<String>,
}

static PLAN_CACHE: Mutex<BTreeMap<String, (f64, Option<String>)>> = Mutex::new(BTreeMap::new());
static LEARNED: Mutex<BTreeMap<std::path::PathBuf, auto::Learned>> = Mutex::new(BTreeMap::new());
/// A provider's plan name is re-read at most this often (seconds).
const PLAN_TTL: f64 = 60.0;

fn plan_of(environment: &RouteEnvironment, provider: &str, now: f64) -> Option<String> {
    let id = provider.strip_prefix("opencode/")?;
    let mut cache = PLAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let key = format!("{}|{id}", environment.state.display());
    if let Some((at, plan)) = cache.get(&key) {
        if now - at < PLAN_TTL {
            return plan.clone();
        }
    }
    let plan = crate::machine::openkodo_usage::plan(environment, id);
    cache.insert(key, (now, plan.clone()));
    plan
}

/// Run `f` on the persisted learned ceilings of this machine.
fn with_learned<R>(
    environment: &RouteEnvironment,
    now: f64,
    f: impl FnOnce(&mut auto::Learned) -> R,
) -> R {
    let dir = auto::state_dir(&environment.state);
    let mut guard = LEARNED.lock().unwrap_or_else(|e| e.into_inner());
    let learned = guard
        .entry(dir.clone())
        .or_insert_with(|| auto::Learned::load(&dir, now));
    f(learned)
}

/// The limits of one provider key: the owner's manual value where set, else what
/// this machine found out, else unlimited.
fn provider_limits(
    environment: &RouteEnvironment,
    manual: Limits,
    provider: &str,
    now: f64,
) -> (Limits, Sources) {
    let plan = plan_of(environment, provider, now);
    let found = with_learned(environment, now, |l| {
        auto::resolve(plan.as_deref(), l, provider, now)
    });
    merge(manual, &found)
}

/// The owner's manual value wins per field; otherwise what was found out.
fn merge(manual: Limits, found: &auto::Auto) -> (Limits, Sources) {
    let pick = |manual: Option<u32>, found: &Option<(u32, String)>| match (manual, found) {
        (Some(n), _) => (Some(n), Some("manual".to_owned())),
        (None, Some((n, why))) => (Some(*n), Some(why.clone())),
        (None, None) => (None, None),
    };
    let (max_slots, slots) = pick(manual.max_slots, &found.slots);
    let (rpm, rpm_source) = pick(manual.rpm, &found.rpm);
    (
        Limits { max_slots, rpm },
        Sources {
            slots,
            rpm: rpm_source,
        },
    )
}

/// The limits that apply to `engine`/`model` now, from a fresh read of the owner's
/// document and what this machine found out. An unreadable document refuses:
/// ignoring it would exceed a plan limit. The provider's own key is always present,
/// so its sessions and requests are counted even while it has no limit.
pub(crate) fn limits_of(
    home: &Path,
    engine: &str,
    model: &str,
) -> CoreResult<Vec<(String, Limits)>> {
    let Some(environment) = environment_of(home) else {
        return Ok(Vec::new());
    };
    let mut out = availability::load(&environment)?.limits(engine, model);
    let provider = provider_key(engine, model);
    let key = format!("provider:{provider}");
    let at = out.iter().position(|(k, _)| *k == key);
    let manual = at.map_or_else(Limits::default, |i| out[i].1);
    let (limits, sources) = provider_limits(&environment, manual, &provider, now_epoch());
    match at {
        Some(i) => out[i].1 = limits,
        None => out.insert(0, (key.clone(), limits)),
    }
    machine(home, |m| m.sources.insert(key, sources));
    Ok(out)
}

/// A rate-limit refusal from `engine`/`model`'s provider: lower and persist its
/// learned ceiling. Other refusals (quota, authentication) are not rate signals.
pub(crate) fn observe_provider_limit(
    home: &Path,
    engine: &str,
    model: &str,
    limit: cortex_engine::ProviderLimit,
) {
    if limit.kind != cortex_engine::LimitKind::Rate {
        return;
    }
    let Some(environment) = environment_of(home) else {
        return;
    };
    let provider = provider_key(engine, model);
    let (in_flight, recent) = limiter_of(home).usage(&format!("provider:{provider}"));
    let now = now_epoch();
    let tier = auto::tier_of(plan_of(&environment, &provider, now).as_deref()).map(|(n, _)| n);
    with_learned(&environment, now, |learned| {
        if learned.observe_rate_limit(&provider, in_flight, recent, tier, now) {
            learned.save(&auto::state_dir(&environment.state), now);
        }
    });
}

/// The slot identity of a finished engine error, for callers that hold only the error.
pub(crate) fn observe_error(home: &Path, engine: &str, model: &str, error: &cortex_engine::Error) {
    if let Some(limit) = error.provider_limit() {
        observe_provider_limit(home, engine, model, limit);
    }
}

/// The slot one session of `engine`/`model` holds for its life.
pub(crate) async fn admit_session(
    home: &Path,
    engine: &str,
    model: &str,
    watch: impl Fn() -> Option<CoreError>,
    on_wait: impl FnMut(&'static str),
) -> CoreResult<SessionSlot> {
    limiter_of(home)
        .session(|| limits_of(home, engine, model), watch, on_wait)
        .await
}

/// Wait for one model request of `engine`/`model` inside its rate limit.
pub(crate) async fn admit_request(home: &Path, engine: &str, model: &str) -> CoreResult<()> {
    limiter_of(home)
        .request(|| limits_of(home, engine, model), || None, |_| {})
        .await
}

/// The live counts for Settings, each with where its limits came from.
pub(crate) fn snapshot(home: &Path) -> Vec<Value> {
    let sources = machine(home, |m| m.sources.clone());
    limiter_of(home)
        .snapshot()
        .into_iter()
        .map(|mut row| {
            if let Some(s) = row["key"].as_str().and_then(|k| sources.get(k)) {
                row["slotsSource"] = json!(s.slots);
                row["rpmSource"] = json!(s.rpm);
            }
            row
        })
        .collect()
}

/// [`snapshot`] plus one idle row for every listed provider that has a limit
/// (manual or automatic) but has not been used yet, so Settings shows it.
pub(crate) fn snapshot_with(
    environment: &RouteEnvironment,
    availability: &availability::Availability,
    providers: &[String],
) -> Vec<Value> {
    let mut rows = snapshot(&environment.home);
    let now = now_epoch();
    for provider in providers {
        let key = format!("provider:{provider}");
        if rows.iter().any(|r| r["key"] == key) {
            continue;
        }
        let (engine, model) = provider
            .split_once('/')
            .map_or((provider.as_str(), String::new()), |(e, rest)| {
                (e, format!("{rest}/m"))
            });
        let manual = availability
            .limits(engine, &model)
            .into_iter()
            .find(|(k, _)| *k == key)
            .map_or_else(Limits::default, |(_, l)| l);
        let (limits, sources) = provider_limits(environment, manual, provider, now);
        if !limits.is_unlimited() {
            rows.push(json!({
                "key":key, "active":0, "waiting":0, "maxSlots":limits.max_slots, "rpm":limits.rpm,
                "requestsLastMinute":0, "slotsSource":sources.slots, "rpmSource":sources.rpm,
            }));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(key: &str, max_slots: Option<u32>, rpm: Option<u32>) -> Vec<(String, Limits)> {
        vec![(key.into(), Limits { max_slots, rpm })]
    }

    #[test]
    fn manual_limits_win_over_found_ones_and_empty_means_auto() {
        let found = auto::Auto {
            slots: auto::tier_of(Some("Go")),
            rpm: Some((
                12,
                "auto: 12 per minute learned from rate-limit errors".into(),
            )),
        };
        let (l, s) = merge(
            Limits {
                max_slots: Some(3),
                rpm: None,
            },
            &found,
        );
        assert_eq!((l.max_slots, l.rpm), (Some(3), Some(12)));
        assert_eq!(s.slots.as_deref(), Some("manual"));
        assert!(s.rpm.unwrap().starts_with("auto: 12"));
        let (l, s) = merge(Limits::default(), &found);
        assert_eq!(l.max_slots, Some(20));
        assert_eq!(s.slots.as_deref(), Some("auto: 20 from plan Go"));
        let (l, s) = merge(Limits::default(), &auto::Auto::default());
        assert!(l.is_unlimited() && s == Sources::default());
    }

    #[test]
    fn unlimited_keys_still_count_sessions_and_requests() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("provider:codex-acp", None, None);
        let _a = limiter.try_session(&l).unwrap();
        let _b = limiter.try_session(&l).unwrap();
        limiter.try_request(&l, Instant::now()).unwrap();
        assert_eq!(limiter.usage("provider:codex-acp"), (2, 1));
        assert!(
            limiter.snapshot().is_empty(),
            "unlimited rows are not listed"
        );
    }

    #[test]
    fn no_limit_never_waits() {
        let limiter = Arc::new(Limiter::default());
        let slots: Vec<_> = (0..100)
            .map(|_| limiter.try_session(&[]).unwrap())
            .collect();
        assert_eq!(slots.len(), 100);
        assert!(limiter.try_request(&[], Instant::now()).is_ok());
        assert!(limiter.snapshot().is_empty());
    }

    #[test]
    fn the_slot_cap_admits_exactly_that_many_and_frees_on_drop() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("provider:opencode/openkodo", Some(20), None);
        let held: Vec<_> = (0..20).map(|_| limiter.try_session(&l).unwrap()).collect();
        assert!(matches!(limiter.try_session(&l), Err(Blocked::Slots)));
        drop(held);
        assert!(limiter.try_session(&l).is_ok());
    }

    #[test]
    fn a_session_counts_against_provider_and_model_and_a_refusal_changes_nothing() {
        let limiter = Arc::new(Limiter::default());
        let both = |model_cap| {
            vec![
                (
                    "provider:p".to_owned(),
                    Limits {
                        max_slots: Some(3),
                        rpm: None,
                    },
                ),
                (
                    "model:p/m".to_owned(),
                    Limits {
                        max_slots: Some(model_cap),
                        rpm: None,
                    },
                ),
            ]
        };
        let a = limiter.try_session(&both(1)).unwrap();
        // The model is full although the provider has room: nothing was taken.
        assert!(limiter.try_session(&both(1)).is_err());
        let other = limits("provider:p", Some(3), None);
        let _b = limiter.try_session(&other).unwrap();
        let _c = limiter.try_session(&other).unwrap();
        assert!(limiter.try_session(&other).is_err());
        drop(a);
        assert!(limiter.try_session(&other).is_ok());
    }

    #[test]
    fn requests_use_a_sliding_minute() {
        let limiter = Limiter::default();
        let l = limits("model:p/m", None, Some(2));
        let start = Instant::now();
        assert!(limiter.try_request(&l, start).is_ok());
        assert!(limiter
            .try_request(&l, start + Duration::from_secs(10))
            .is_ok());
        assert_eq!(
            limiter.try_request(&l, start + Duration::from_secs(20)),
            Err(Blocked::Rate(Duration::from_secs(40)))
        );
        // The first entry leaves the window; the second still counts.
        assert!(limiter
            .try_request(&l, start + Duration::from_secs(61))
            .is_ok());
        assert!(matches!(
            limiter.try_request(&l, start + Duration::from_secs(62)),
            Err(Blocked::Rate(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_target_waits_then_is_admitted_and_is_visible() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("provider:p", Some(1), None);
        let first = limiter.try_session(&l).unwrap();
        let waiter = {
            let (limiter, l) = (limiter.clone(), l.clone());
            tokio::spawn(async move {
                let mut reasons = Vec::new();
                let slot = limiter
                    .session(|| Ok(l.clone()), || None, |r| reasons.push(r))
                    .await
                    .unwrap();
                (slot, reasons)
            })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(limiter.snapshot()[0]["waiting"], 1);
        assert_eq!(limiter.snapshot()[0]["active"], 1);
        drop(first);
        let (_slot, reasons) = waiter.await.unwrap();
        assert_eq!(reasons, [SLOT_REASON]);
        assert_eq!(limiter.snapshot()[0]["waiting"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_session_stops_when_its_work_is_interrupted() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("provider:p", Some(1), None);
        let _held = limiter.try_session(&l).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stop = Arc::new(stop);
        let flag = stop.clone();
        let task = {
            let (limiter, l) = (limiter.clone(), l.clone());
            tokio::spawn(async move {
                limiter
                    .session(
                        || Ok(l.clone()),
                        || {
                            flag.load(std::sync::atomic::Ordering::SeqCst)
                                .then_some(CoreError::Refused("native_task_interrupted"))
                        },
                        |_| {},
                    )
                    .await
                    .err()
            })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = task.await.unwrap().unwrap();
        assert!(matches!(
            error,
            CoreError::Refused("native_task_interrupted")
        ));
        assert_eq!(limiter.snapshot()[0]["waiting"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_pending_session_and_request_removes_each_waiter() {
        let limiter = Arc::new(Limiter::default());
        let mut keys = limits("provider:p", Some(1), Some(1));
        keys.extend(limits("model:p/m", Some(1), Some(1)));
        let _held = limiter.try_session(&keys).unwrap();
        limiter
            .try_request(&keys, tokio::time::Instant::now().into_std())
            .unwrap();
        let mut session = Box::pin(limiter.session(|| Ok(keys.clone()), || None, |_| {}));
        let mut request = Box::pin(limiter.request(|| Ok(keys.clone()), || None, |_| {}));
        assert!(futures::poll!(&mut session).is_pending());
        assert!(futures::poll!(&mut request).is_pending());
        let check = |waiting: u32| {
            let rows = limiter.snapshot();
            assert_eq!(rows.len(), 2);
            for row in rows {
                assert_eq!(row["waiting"], waiting);
                assert_eq!(row["active"], 1);
                assert_eq!(row["requestsLastMinute"], 1);
            }
        };
        check(2);
        drop(session);
        check(1);
        drop(request);
        check(0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_over_the_rate_waits_for_the_window() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("model:p/m", None, Some(1));
        let started = tokio::time::Instant::now();
        for _ in 0..2 {
            limiter
                .request(|| Ok(l.clone()), || None, |_| {})
                .await
                .unwrap();
        }
        assert!(started.elapsed() >= Duration::from_secs(60));
    }
}

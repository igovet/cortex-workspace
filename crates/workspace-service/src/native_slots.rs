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
use crate::native_routes::{
    availability::{self, Limits},
    RouteEnvironment,
};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, OnceLock, RwLock},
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
        for (key, l) in limits {
            if l.max_slots.is_some() {
                map.get_mut(key).unwrap().active += 1;
                keys.push(key.clone());
            }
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
            let Some(rpm) = l.rpm else { continue };
            let entry = map.entry(key.clone()).or_default();
            entry.limits = *l;
            while entry
                .requests
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= WINDOW)
            {
                entry.requests.pop_front();
            }
            if entry.requests.len() >= rpm as usize {
                let free = entry
                    .requests
                    .front()
                    .map_or(WINDOW, |at| WINDOW.saturating_sub(now.saturating_duration_since(*at)));
                wait = Some(wait.map_or(free, |w| w.max(free)));
            }
        }
        if let Some(wait) = wait {
            return Err(Blocked::Rate(wait.max(Duration::from_millis(10))));
        }
        for (key, l) in limits {
            if l.rpm.is_some() {
                map.get_mut(key).unwrap().requests.push_back(now);
            }
        }
        Ok(())
    }

    fn waiting(&self, limits: &[(String, Limits)], delta: i32) {
        let mut map = self.map();
        for (key, _) in limits {
            let entry = map.entry(key.clone()).or_default();
            entry.waiting = entry.waiting.saturating_add_signed(delta);
        }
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
        let mut told = false;
        let mut counted: Vec<(String, Limits)> = Vec::new();
        let result = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(error) = watch() {
                break Err(error);
            }
            let current = match limits() {
                Ok(l) => l,
                Err(e) => break Err(e),
            };
            match self.try_session(&current) {
                Ok(slot) => break Ok(slot),
                Err(_) => {
                    if !told {
                        told = true;
                        on_wait(SLOT_REASON);
                        self.waiting(&current, 1);
                        counted = current;
                    }
                }
            }
            tokio::select! {
                () = &mut changed => {}
                () = tokio::time::sleep(RECHECK) => {}
            }
        };
        if told {
            self.waiting(&counted, -1);
        }
        result
    }

    /// Wait for one request entry on the target's rate window.
    pub(crate) async fn request(
        self: &Arc<Self>,
        limits: impl Fn() -> CoreResult<Vec<(String, Limits)>>,
        watch: impl Fn() -> Option<CoreError>,
        mut on_wait: impl FnMut(&'static str),
    ) -> CoreResult<()> {
        let mut told = false;
        let mut counted: Vec<(String, Limits)> = Vec::new();
        let result = loop {
            if let Some(error) = watch() {
                break Err(error);
            }
            let current = match limits() {
                Ok(l) => l,
                Err(e) => break Err(e),
            };
            match self.try_request(&current, tokio::time::Instant::now().into_std()) {
                Ok(()) => break Ok(()),
                Err(Blocked::Rate(wait)) => {
                    if !told {
                        told = true;
                        on_wait(RPM_REASON);
                        self.waiting(&current, 1);
                        counted = current;
                    }
                    tokio::time::sleep(wait.min(RECHECK)).await;
                }
                Err(Blocked::Slots) => unreachable!("requests never wait for slots"),
            }
        };
        if told {
            self.waiting(&counted, -1);
        }
        result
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

static GLOBAL: OnceLock<Arc<Limiter>> = OnceLock::new();
static ENVIRONMENT: RwLock<Option<RouteEnvironment>> = RwLock::new(None);

pub(crate) fn global() -> Arc<Limiter> {
    GLOBAL.get_or_init(|| Arc::new(Limiter::default())).clone()
}

/// Remember where this machine's settings live. Called when a session route is
/// resolved; until then (and in tests without it) nothing is limited.
pub(crate) fn register(environment: &RouteEnvironment) {
    *ENVIRONMENT.write().unwrap_or_else(|e| e.into_inner()) = Some(environment.clone());
}

/// The limits that apply to `engine`/`model` now, from a fresh read of the owner's
/// document. An unreadable document refuses: ignoring it would exceed a plan limit.
pub(crate) fn limits_of(engine: &str, model: &str) -> CoreResult<Vec<(String, Limits)>> {
    let environment = ENVIRONMENT.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(environment) = environment else {
        return Ok(Vec::new());
    };
    Ok(availability::load(&environment)?.limits(engine, model))
}

/// The slot one session of `engine`/`model` holds for its life.
pub(crate) async fn admit_session(
    engine: &str,
    model: &str,
    watch: impl Fn() -> Option<CoreError>,
    on_wait: impl FnMut(&'static str),
) -> CoreResult<SessionSlot> {
    global()
        .session(|| limits_of(engine, model), watch, on_wait)
        .await
}

/// Wait for one model request of `engine`/`model` inside its rate limit.
pub(crate) async fn admit_request(engine: &str, model: &str) -> CoreResult<()> {
    global()
        .request(|| limits_of(engine, model), || None, |_| {})
        .await
}

/// The live counts for Settings.
pub(crate) fn snapshot() -> Vec<Value> {
    global().snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(key: &str, max_slots: Option<u32>, rpm: Option<u32>) -> Vec<(String, Limits)> {
        vec![(key.into(), Limits { max_slots, rpm })]
    }

    #[test]
    fn no_limit_never_waits() {
        let limiter = Arc::new(Limiter::default());
        let slots: Vec<_> = (0..100).map(|_| limiter.try_session(&[]).unwrap()).collect();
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
                ("provider:p".to_owned(), Limits { max_slots: Some(3), rpm: None }),
                ("model:p/m".to_owned(), Limits { max_slots: Some(model_cap), rpm: None }),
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
        assert!(limiter.try_request(&l, start + Duration::from_secs(10)).is_ok());
        assert_eq!(
            limiter.try_request(&l, start + Duration::from_secs(20)),
            Err(Blocked::Rate(Duration::from_secs(40)))
        );
        // The first entry leaves the window; the second still counts.
        assert!(limiter.try_request(&l, start + Duration::from_secs(61)).is_ok());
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
        assert!(matches!(error, CoreError::Refused("native_task_interrupted")));
        assert_eq!(limiter.snapshot()[0]["waiting"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_over_the_rate_waits_for_the_window() {
        let limiter = Arc::new(Limiter::default());
        let l = limits("model:p/m", None, Some(1));
        let started = tokio::time::Instant::now();
        for _ in 0..2 {
            limiter.request(|| Ok(l.clone()), || None, |_| {}).await.unwrap();
        }
        assert!(started.elapsed() >= Duration::from_secs(60));
    }
}

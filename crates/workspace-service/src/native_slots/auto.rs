//! Limits the service finds out for itself, so the owner need not type them.
//!
//! Two sources, both real and observable today; nothing is guessed:
//!
//! * **Plan tier.** OpenKodo's usage response (the one the plugin reads at
//!   `GET /api/plugin/usage`) carries the account's plan name in `plan` (`Go`,
//!   `Pro`, ...). [`PLAN_TIERS`] maps it to the concurrent-request limit the
//!   provider publishes. OpenKodo publishes no requests-per-minute figure, so none
//!   is derived.
//! * **Learned ceilings.** The engines hide HTTP headers behind ACP, so response
//!   headers are not observable. What is observable is the engine's typed
//!   rate-limit refusal (`ProviderLimit` of kind `Rate`: Codex `rateLimitExceeded`,
//!   Claude `rate_limit`). On one, the provider's concurrency ceiling drops to the
//!   sessions in flight (when two or more were) or its per-minute ceiling to the
//!   requests of the last minute (when one session was). A ceiling then recovers
//!   additively with time and is forgotten after a day without a signal, so a
//!   transient limit never sticks. Quota refusals are not rate signals and are
//!   ignored.
//!
//! The effective limit of a field is the owner's manual value, else the tier, else
//! the learned ceiling (the lower of tier and ceiling when both exist), else
//! unlimited. Learned ceilings persist in `learned-limits.json` of the service's
//! state folder.
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Concurrent requests per OpenKodo plan from https://openkodo.ai/pricing, checked 2026-12-10.
pub(crate) const PLAN_TIERS: [(&str, u32); 4] =
    [("lite", 5), ("go", 20), ("pro", 40), ("max", 200)];

/// Concurrent-request limit of a plan name from the usage response.
pub(crate) fn concurrency_of_plan(plan: &str) -> Option<u32> {
    let plan = plan.trim();
    PLAN_TIERS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(plan))
        .map(|(_, n)| *n)
}

/// A ceiling regains one unit this often (seconds) after the signal.
pub(crate) const SLOT_STEP: f64 = 300.0;
pub(crate) const RPM_STEP: f64 = 60.0;
/// A ceiling with no new signal for this long is forgotten (seconds).
pub(crate) const DECAY: f64 = 86_400.0;
/// Signals this close to the last lowering (seconds) are the same burst.
pub(crate) const BURST: f64 = 30.0;
const FILE: &str = "learned-limits.json";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ceiling {
    pub value: u32,
    pub at: f64,
}
impl Ceiling {
    fn current(self, now: f64, step: f64) -> Option<u32> {
        let elapsed = (now - self.at).max(0.0);
        (elapsed < DECAY).then(|| self.value.saturating_add((elapsed / step) as u32))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Learned {
    slots: BTreeMap<String, Ceiling>,
    rpm: BTreeMap<String, Ceiling>,
}

impl Learned {
    pub(crate) fn slots(&self, key: &str, now: f64) -> Option<u32> {
        self.slots.get(key)?.current(now, SLOT_STEP)
    }
    pub(crate) fn rpm(&self, key: &str, now: f64) -> Option<u32> {
        self.rpm.get(key)?.current(now, RPM_STEP)
    }

    /// A rate-limit refusal on `key` with `in_flight` sessions open (the failing one
    /// included) and `recent` requests in the last minute. Returns whether anything
    /// changed. `tier` is the plan's own ceiling, which a first signal starts from.
    pub(crate) fn observe_rate_limit(
        &mut self,
        key: &str,
        in_flight: u32,
        recent: u32,
        tier: Option<u32>,
        now: f64,
    ) -> bool {
        let slots_mode = in_flight >= 2;
        let (map, step, seen) = if slots_mode {
            (&mut self.slots, SLOT_STEP, in_flight)
        } else {
            (&mut self.rpm, RPM_STEP, recent)
        };
        let known = map.get(key).copied();
        if known.is_some_and(|c| now - c.at < BURST && now >= c.at) {
            return false;
        }
        let standing =
            known
                .and_then(|c| c.current(now, step))
                .or(if slots_mode { tier } else { None });
        let value = standing.map_or(seen, |s| s.min(seen)).max(1);
        map.insert(key.to_owned(), Ceiling { value, at: now });
        true
    }

    fn forget_decayed(&mut self, now: f64) {
        self.slots.retain(|_, c| now - c.at < DECAY);
        self.rpm.retain(|_, c| now - c.at < DECAY);
    }

    fn to_json(&self) -> Value {
        let table = |m: &BTreeMap<String, Ceiling>| {
            Value::Object(
                m.iter()
                    .map(|(k, c)| (k.clone(), json!({"value":c.value,"at":c.at})))
                    .collect::<Map<_, _>>(),
            )
        };
        json!({"version":1,"slots":table(&self.slots),"rpm":table(&self.rpm)})
    }

    fn from_json(value: &Value, now: f64) -> Self {
        let table = |name: &str| -> BTreeMap<String, Ceiling> {
            value[name]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| {
                    let value = u32::try_from(v["value"].as_u64()?)
                        .ok()
                        .filter(|n| *n >= 1)?;
                    let at = v["at"].as_f64().filter(|a| a.is_finite())?;
                    Some((
                        k.clone(),
                        Ceiling {
                            value,
                            at: at.min(now),
                        },
                    ))
                })
                .collect()
        };
        let mut learned = Self {
            slots: table("slots"),
            rpm: table("rpm"),
        };
        learned.forget_decayed(now);
        learned
    }

    /// The stored ceilings, or none when the file is absent or unreadable: a learned
    /// ceiling is advisory, so a damaged file only forgets it.
    pub(crate) fn load(dir: &Path, now: f64) -> Self {
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map_or_else(Self::default, |v| Self::from_json(&v, now))
    }

    pub(crate) fn save(&self, dir: &Path, now: f64) {
        let mut copy = self.clone();
        copy.forget_decayed(now);
        let _ = cortex_core::store::locks::private_directory(dir, true);
        let _ = crate::config_read_model::usage_refresh::write_private(
            &dir.join(FILE),
            &copy.to_json(),
        );
    }
}

/// What this machine finds out for one provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Auto {
    pub slots: Option<(u32, String)>,
    pub rpm: Option<(u32, String)>,
}

pub(crate) fn tier_of(plan: Option<&str>) -> Option<(u32, String)> {
    let plan = plan?;
    let n = concurrency_of_plan(plan)?;
    Some((n, format!("auto: {n} from plan {}", plan.trim())))
}

/// The automatic limits of one provider (`codex-acp`, `opencode/openkodo`, ...).
pub(crate) fn resolve(plan: Option<&str>, learned: &Learned, key: &str, now: f64) -> Auto {
    let tier = tier_of(plan);
    let slots = match (tier, learned.slots(key, now)) {
        (Some((t, _)), Some(l)) if l < t => {
            Some((l, format!("auto: {l} learned from rate-limit errors")))
        }
        (Some(tier), _) => Some(tier),
        (None, Some(l)) => Some((l, format!("auto: {l} learned from rate-limit errors"))),
        (None, None) => None,
    };
    let rpm = learned.rpm(key, now).map(|l| {
        (
            l,
            format!("auto: {l} per minute learned from rate-limit errors"),
        )
    });
    Auto { slots, rpm }
}

pub(crate) fn state_dir(state: &Path) -> PathBuf {
    state.join("cortex")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_names_map_to_the_published_concurrency() {
        for (plan, n) in [("Lite", 5), ("Go", 20), ("pro", 40), (" MAX ", 200)] {
            assert_eq!(concurrency_of_plan(plan), Some(n), "{plan}");
        }
        for plan in ["No plan", "", "Go Plus", "Enterprise"] {
            assert_eq!(concurrency_of_plan(plan), None, "{plan}");
        }
        assert_eq!(tier_of(Some("Go")).unwrap().1, "auto: 20 from plan Go");
        assert!(tier_of(None).is_none());
    }

    #[test]
    fn an_unknown_provider_is_unlimited_until_a_signal() {
        let learned = Learned::default();
        assert_eq!(
            resolve(None, &learned, "codex-acp", 1000.0),
            Auto::default()
        );
    }

    #[test]
    fn a_rate_limit_lowers_the_ceiling_then_it_recovers_and_is_forgotten() {
        let mut learned = Learned::default();
        let key = "codex-acp";
        assert!(learned.observe_rate_limit(key, 6, 40, None, 1000.0));
        assert_eq!(learned.slots(key, 1000.0), Some(6));
        let found = resolve(None, &learned, key, 1000.0);
        assert_eq!(found.slots.unwrap().0, 6);
        assert!(found.rpm.is_none());
        // Another refusal in the same burst changes nothing; a later one lowers it.
        assert!(!learned.observe_rate_limit(key, 3, 40, None, 1010.0));
        assert!(learned.observe_rate_limit(key, 4, 40, None, 1100.0));
        assert_eq!(learned.slots(key, 1100.0), Some(4));
        // Additive recovery, one slot per step.
        assert_eq!(learned.slots(key, 1100.0 + SLOT_STEP * 3.0 + 1.0), Some(7));
        // Forgotten after a day without a signal.
        assert_eq!(learned.slots(key, 1100.0 + DECAY + 1.0), None);
    }

    #[test]
    fn a_single_session_refusal_learns_a_request_rate_and_never_below_one() {
        let mut learned = Learned::default();
        assert!(learned.observe_rate_limit("opencode/x", 1, 25, None, 50.0));
        assert_eq!(learned.rpm("opencode/x", 50.0), Some(25));
        assert_eq!(learned.slots("opencode/x", 50.0), None);
        assert_eq!(learned.rpm("opencode/x", 50.0 + RPM_STEP * 2.0), Some(27));
        let mut learned = Learned::default();
        learned.observe_rate_limit("p", 1, 0, None, 0.0);
        assert_eq!(learned.rpm("p", 0.0), Some(1));
    }

    #[test]
    fn the_plan_tier_caps_a_learned_ceiling_only_from_below() {
        let mut learned = Learned::default();
        // First signal starts from the tier: 30 in flight cannot raise 20.
        learned.observe_rate_limit("opencode/openkodo", 30, 0, Some(20), 0.0);
        let found = resolve(Some("Go"), &learned, "opencode/openkodo", 0.0);
        assert_eq!(found.slots.unwrap().0, 20);
        let mut learned = Learned::default();
        learned.observe_rate_limit("opencode/openkodo", 8, 0, Some(20), 0.0);
        let found = resolve(Some("Go"), &learned, "opencode/openkodo", 0.0);
        assert_eq!(
            found.slots.unwrap(),
            (8, "auto: 8 learned from rate-limit errors".into())
        );
        // After recovery past the tier the tier applies again.
        let found = resolve(Some("Go"), &learned, "opencode/openkodo", SLOT_STEP * 20.0);
        assert_eq!(found.slots.unwrap().0, 20);
    }

    #[test]
    fn learned_ceilings_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("cortex-learned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut learned = Learned::default();
        learned.observe_rate_limit("codex-acp", 5, 0, None, 2000.0);
        learned.observe_rate_limit("claude-agent-acp", 1, 9, None, 2000.0);
        learned.save(&dir, 2000.0);
        let restored = Learned::load(&dir, 2030.0);
        assert_eq!(restored.slots("codex-acp", 2030.0), Some(5));
        assert_eq!(restored.rpm("claude-agent-acp", 2030.0), Some(9));
        // A day later nothing remains; a damaged file forgets quietly.
        assert_eq!(
            Learned::load(&dir, 2000.0 + DECAY + 1.0),
            Learned::default()
        );
        std::fs::write(dir.join(FILE), b"not json").unwrap();
        assert_eq!(Learned::load(&dir, 2100.0), Learned::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

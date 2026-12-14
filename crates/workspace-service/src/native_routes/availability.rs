//! Owner-set availability of providers and models: which are unlimited, and when
//! (in the owner's local 24-hour time) a provider or model may be used at all.
//!
//! The owner's document (`model-availability.json`, one `ModelAvailability` of
//! `rules`) holds two kinds of rule:
//!
//! * a **provider** rule targets an engine (`codex-acp`) or, for OpenCode, one of
//!   its providers (`opencode/nexum`);
//! * a **model** rule targets one exact model (`opencode/nexum/qwen-4-max`).
//!
//! A rule may mark its target `unlimited` (no plan limit to ration) and/or give it
//! a working-time `window` (`start` and `end`, `HH:MM`, 24 hours, local time; an
//! end before the start crosses midnight). Without a window the target is always
//! available. A provider's window wins over the window of its models; a model's
//! own window applies only when its provider has none.
//!
//! Selection reads this in three ways, all deterministic and offline:
//!
//! * a route outside its window is not a candidate of any new decision (workers,
//!   the coordinator, auxiliary jobs, the route menu); an exact pin or a recorded
//!   user request is never substituted, so it waits for its window like for any
//!   other temporary unavailability;
//! * when the candidates of one decision mix unlimited routes with plan-limited
//!   ones, the pace of each limited plan decides which side goes first (see
//!   [`pace`]): a plan whose weekly limit still covers today's work at the
//!   observed pace is used before the unlimited routes, one that does not is used
//!   after them;
//! * nothing else changes. With no rule at all the file is absent or empty and no
//!   decision differs from before.
use super::{cost, policy, Candidate, RouteEnvironment, RouteResolver};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The owner's availability document, next to the other machine settings.
pub(crate) const FILE: &str = "model-availability.json";
/// The share of a weekly limit one day of a seven-day week may use when no
/// consumption has been observed: 100% / 7, about 14%.
pub(crate) const DEFAULT_DAILY_SHARE: f64 = 100.0 / 7.0;
/// The observed span a consumption average needs before it replaces the default.
const MIN_HISTORY_DAYS: f64 = 1.0;
/// Resets within this many seconds are the same window epoch.
const SAME_EPOCH: f64 = 120.0;
const DAY: f64 = 86_400.0;
const ENGINES: [&str; 3] = ["claude-agent-acp", "codex-acp", "opencode"];
const CODE: &str = "invalid_model_availability";

fn invalid() -> CoreError {
    CoreError::Refused(CODE)
}

/// A daily working-time window in minutes after local midnight. `end` may be 1440
/// (`24:00`); `start` is always below it. Start and end never coincide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    start: u16,
    end: u16,
}

fn minutes(text: &str) -> Option<u16> {
    let (hours, mins) = text.split_once(':')?;
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if hours.len() > 2 || mins.len() != 2 || !digits(hours) || !digits(mins) {
        return None;
    }
    let (hours, mins): (u16, u16) = (hours.parse().ok()?, mins.parse().ok()?);
    (mins < 60 && (hours < 24 || (hours == 24 && mins == 0))).then_some(hours * 60 + mins)
}

fn clock_text(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

impl Window {
    /// `None` for text that is no 24-hour time, or for a window that would never
    /// close or never open (the same start and end, or `00:00` to `24:00`):
    /// an always-available target has no window at all.
    pub(crate) fn parse(start: &str, end: &str) -> Option<Self> {
        let (start, end) = (minutes(start)?, minutes(end)?);
        (start < 1440 && start != end % 1440).then_some(Self { start, end })
    }
    /// Whether `minute` (after local midnight) is inside the window.
    pub(crate) fn contains(self, minute: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }
    fn to_json(self) -> Value {
        json!({"start":clock_text(self.start),"end":clock_text(self.end)})
    }
}

/// What one rule sets on its target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rule {
    pub unlimited: bool,
    pub window: Option<Window>,
    /// Most concurrent model sessions on the target (`None`: unlimited).
    pub max_slots: Option<u32>,
    /// Most model requests a minute on the target (`None`: unlimited).
    pub rpm: Option<u32>,
}

/// The concurrency and request-rate limits one target carries. `None` is unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Limits {
    pub max_slots: Option<u32>,
    pub rpm: Option<u32>,
}
impl Limits {
    pub(crate) fn is_unlimited(self) -> bool {
        self.max_slots.is_none() && self.rpm.is_none()
    }
}

/// The settings that apply to one exact model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Effective {
    pub unlimited: bool,
    pub window: Option<Window>,
}

/// The provider an exact model belongs to: its engine, or for OpenCode the
/// provider named by the model id (`nexum/qwen-4-max` belongs to `opencode/nexum`).
pub(crate) fn provider_key(engine: &str, model: &str) -> String {
    match (engine, model.split_once('/')) {
        ("opencode", Some((provider, _))) if !provider.is_empty() => format!("opencode/{provider}"),
        _ => engine.to_owned(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Availability {
    providers: BTreeMap<String, Rule>,
    models: BTreeMap<String, Rule>,
}

fn clean(text: &str, limit: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= limit
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_target(scope: &str, target: &str) -> bool {
    match scope {
        "provider" => {
            ENGINES.contains(&target)
                || target
                    .strip_prefix("opencode/")
                    .is_some_and(|p| clean(p, 128) && !p.contains('/'))
        }
        "model" => target
            .split_once('/')
            .is_some_and(|(engine, model)| ENGINES.contains(&engine) && clean(model, 256)),
        _ => false,
    }
}

impl Availability {
    pub(crate) fn parse(bytes: Option<&[u8]>) -> CoreResult<Self> {
        let Some(bytes) = bytes else {
            return Ok(Self::default());
        };
        let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        Self::from_value(&value)
    }

    /// Validate one document (schema, targets, windows and duplicates). A rule
    /// that sets nothing is refused: the document holds only what is in force.
    pub(crate) fn from_value(value: &Value) -> CoreResult<Self> {
        workspace_protocol::validate("ModelAvailability", value).map_err(|_| invalid())?;
        let mut out = Self::default();
        for rule in value["rules"].as_array().into_iter().flatten() {
            let (Some(scope), Some(target)) = (rule["scope"].as_str(), rule["target"].as_str())
            else {
                return Err(invalid());
            };
            if !valid_target(scope, target) {
                return Err(invalid());
            }
            let window = match &rule["window"] {
                Value::Null => None,
                w => Some(
                    w["start"]
                        .as_str()
                        .zip(w["end"].as_str())
                        .and_then(|(start, end)| Window::parse(start, end))
                        .ok_or_else(invalid)?,
                ),
            };
            let unlimited = rule["unlimited"].as_bool().unwrap_or(false);
            let count = |name: &str, max: u64| -> CoreResult<Option<u32>> {
                match &rule[name] {
                    Value::Null => Ok(None),
                    v => v
                        .as_u64()
                        .filter(|n| (1..=max).contains(n))
                        .map(|n| Some(n as u32))
                        .ok_or_else(invalid),
                }
            };
            let (max_slots, rpm) = (count("maxSlots", 10_000)?, count("rpm", 100_000)?);
            if !unlimited && window.is_none() && max_slots.is_none() && rpm.is_none() {
                return Err(invalid());
            }
            let map = if scope == "provider" {
                &mut out.providers
            } else {
                &mut out.models
            };
            if map
                .insert(
                    target.to_owned(),
                    Rule {
                        unlimited,
                        window,
                        max_slots,
                        rpm,
                    },
                )
                .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(out)
    }

    /// The document as the owner's file and Settings carry it: provider rules, then
    /// model rules, each in target order, holding only what is in force.
    pub(crate) fn document(&self) -> Value {
        let rules = |scope: &str, map: &BTreeMap<String, Rule>| -> Vec<Value> {
            map.iter()
                .map(|(target, r)| {
                    let mut rule = json!({"scope":scope,"target":target});
                    if r.unlimited {
                        rule["unlimited"] = json!(true);
                    }
                    if let Some(w) = r.window {
                        rule["window"] = w.to_json();
                    }
                    if let Some(n) = r.max_slots {
                        rule["maxSlots"] = json!(n);
                    }
                    if let Some(n) = r.rpm {
                        rule["rpm"] = json!(n);
                    }
                    rule
                })
                .collect()
        };
        let mut all = rules("provider", &self.providers);
        all.extend(rules("model", &self.models));
        json!({"rules":all})
    }

    pub(crate) fn any_unlimited(&self) -> bool {
        self.providers
            .values()
            .chain(self.models.values())
            .any(|r| r.unlimited)
    }

    /// Every limit that applies to one exact model, each under the key its sessions
    /// are counted by: the engine rule, the provider rule (OpenCode) and the model
    /// rule. A session counts once against each key that carries a limit, so the
    /// provider cap bounds all its models together and a model cap only that model.
    pub(crate) fn limits(&self, engine: &str, model: &str) -> Vec<(String, Limits)> {
        let key = provider_key(engine, model);
        let mut out = Vec::new();
        let mut add = |scope: &str, target: &str, rule: Option<&Rule>| {
            if let Some(rule) = rule {
                let limits = Limits {
                    max_slots: rule.max_slots,
                    rpm: rule.rpm,
                };
                if !limits.is_unlimited() {
                    out.push((format!("{scope}:{target}"), limits));
                }
            }
        };
        add("provider", engine, self.providers.get(engine));
        if key != engine {
            add("provider", &key, self.providers.get(&key));
        }
        let target = format!("{engine}/{model}");
        add("model", &target, self.models.get(&target));
        out
    }

    /// The settings of one exact model: unlimited when its provider or the model
    /// itself is; the provider's window, else the model's own.
    pub(crate) fn effective(&self, engine: &str, model: &str) -> Effective {
        let key = provider_key(engine, model);
        let provider = [
            self.providers.get(&key),
            (key != engine)
                .then(|| self.providers.get(engine))
                .flatten(),
        ];
        let own = self.models.get(&format!("{engine}/{model}"));
        Effective {
            unlimited: provider.iter().flatten().any(|r| r.unlimited)
                || own.is_some_and(|r| r.unlimited),
            window: provider
                .iter()
                .flatten()
                .find_map(|r| r.window)
                .or_else(|| own.and_then(|r| r.window)),
        }
    }
}

/// The owner's document, read from the machine settings folder. An absent file is
/// no rule; an unreadable or invalid one refuses (`invalid_model_availability`),
/// never silently ignored: ignoring a window would use a model off hours.
pub(crate) fn load(environment: &RouteEnvironment) -> CoreResult<Availability> {
    let bytes = super::read_bytes(&environment.config.join("cortex").join(FILE), true)?;
    Availability::parse(bytes.as_deref())
}

/// Whether `engine`/`model` may be used now. A fresh read of the document, for the
/// places that hold only a selected route (session creation, health checks).
pub(crate) fn open_now(
    environment: &RouteEnvironment,
    engine: &str,
    model: &str,
) -> CoreResult<bool> {
    let availability = load(environment)?;
    Ok(availability
        .effective(engine, model)
        .window
        .is_none_or(|w| w.contains(local_minutes(policy::pass_clock()))))
}

/// The refusal for a route outside its working-time window. A blocked route in the
/// automatic ladders (`route_blocked`), so the coordinator moves to another model.
pub(crate) const OUTSIDE_HOURS: &str =
    cortex_core::lifecycle::automatic::MODEL_OUTSIDE_WORKING_HOURS;

/// Local broken-down time of an epoch (the owner's own zone, from the host).
fn local_tm(epoch: f64) -> Option<libc::tm> {
    let seconds = epoch.floor() as libc::time_t;
    // SAFETY: `localtime_r` writes only into the zeroed `tm` it is given and reads
    // the one `time_t` by reference; both outlive the call.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let done = unsafe { libc::localtime_r(&seconds, &mut parts) };
    (!done.is_null()).then_some(parts)
}

/// Minutes after the owner's local midnight at `epoch`.
pub(crate) fn local_minutes(epoch: f64) -> u16 {
    local_tm(epoch).map_or(0, |t| (t.tm_hour * 60 + t.tm_min) as u16)
}

fn local_date(epoch: f64) -> String {
    local_tm(epoch).map_or_else(String::new, |t| {
        format!(
            "{:04}-{:02}-{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday
        )
    })
}

/// Where a plan-limited provider stands against its weekly limit, and whether the
/// rest of the limit covers the work still to come.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pace {
    /// Percent of the weekly limit used so far.
    pub used: f64,
    pub remaining: f64,
    pub resets_at: f64,
    pub days_left: f64,
    /// What the rest of the limit allows per day until the reset (the whole rest
    /// when less than a day is left).
    pub daily_budget: f64,
    /// What one day is expected to use: the observed average, else the default
    /// share of a seven-day week.
    pub expected_daily: f64,
    /// The span the average was observed over; `None`: the default share.
    pub observed_days: Option<f64>,
    /// The rest of the limit covers one more day at the expected use.
    pub enough_today: bool,
    /// At the expected daily use the limit lasts until its reset.
    pub lasts_until_reset: bool,
}

impl Pace {
    /// The plan can carry today's work and the days after it.
    pub(crate) fn ample(&self) -> bool {
        self.enough_today && self.lasts_until_reset
    }
}

/// The pace of one weekly limit: `used` percent now, resetting at `resets_at`,
/// at epoch `now`; `history` is the observed average daily use (percent) and the
/// days it spans, when known.
pub(crate) fn pace(used: f64, resets_at: f64, now: f64, history: Option<(f64, f64)>) -> Pace {
    let remaining = (100.0 - used).max(0.0);
    let days_left = ((resets_at - now) / DAY).max(0.0);
    let (expected_daily, observed_days) = match history {
        Some((average, days)) if average > 0.0 => (average, Some(days)),
        _ => (DEFAULT_DAILY_SHARE, None),
    };
    Pace {
        used,
        remaining,
        resets_at,
        days_left,
        daily_budget: remaining / days_left.max(1.0),
        expected_daily,
        observed_days,
        enough_today: remaining >= expected_daily,
        lasts_until_reset: expected_daily * days_left <= remaining,
    }
}

/// The weekly consumption of one connection's limit window as the machine journal
/// observed it: percent used per day, and the days observed. Consecutive samples
/// of one window epoch pair up; a drop (a reset) and the gap across one are not
/// counted. `None` until a full day of one epoch has been observed.
pub(crate) fn observed_daily(
    journal: &cost::Journal,
    connection: &str,
    window: &str,
) -> Option<(f64, f64)> {
    let mut samples: Vec<&cost::Sample> = journal
        .samples
        .iter()
        .filter(|s| s.connection == connection && s.window == window)
        .collect();
    samples.sort_by(|a, b| a.at.total_cmp(&b.at));
    let (mut points, mut span) = (0.0, 0.0);
    for pair in samples.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let elapsed = b.at - a.at;
        if (a.resets_at - b.resets_at).abs() > SAME_EPOCH || elapsed <= 0.0 {
            continue;
        }
        span += elapsed;
        points += (b.used - a.used).max(0.0);
    }
    let days = span / DAY;
    (days >= MIN_HISTORY_DAYS).then(|| (points / days, days))
}

/// The percent of the window used per local day over the last `days` days, newest
/// last, attributed to the day each observed increase was seen.
fn recent_days(
    journal: &cost::Journal,
    connection: &str,
    window: &str,
    now: f64,
    days: usize,
) -> Vec<(String, f64)> {
    let mut samples: Vec<&cost::Sample> = journal
        .samples
        .iter()
        .filter(|s| s.connection == connection && s.window == window)
        .collect();
    samples.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut per_day: BTreeMap<String, f64> = BTreeMap::new();
    for pair in samples.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if (a.resets_at - b.resets_at).abs() > SAME_EPOCH || b.at <= a.at {
            continue;
        }
        *per_day.entry(local_date(b.at)).or_default() += (b.used - a.used).max(0.0);
    }
    (0..days)
        .rev()
        .map(|back| {
            let date = local_date(now - back as f64 * DAY);
            let used = per_day.get(&date).copied().unwrap_or(0.0);
            (date, used)
        })
        .collect()
}

impl RouteResolver {
    /// Pin the clock of this resolver's window checks to `epoch` (seconds). Tests
    /// and previews that must not depend on the wall clock use it.
    pub fn with_clock(mut self, epoch: f64) -> Self {
        self.clock = Some(epoch);
        self
    }

    fn clock_now(&self) -> f64 {
        self.clock.unwrap_or_else(policy::pass_clock)
    }

    pub(super) fn availability_of(&self, c: &Candidate) -> Effective {
        self.availability.effective(c.engine(), c.model())
    }

    /// The route is inside its working-time window now (always, without a window).
    pub(super) fn window_open(&self, c: &Candidate) -> bool {
        self.availability_of(c)
            .window
            .is_none_or(|w| w.contains(local_minutes(self.clock_now())))
    }

    pub(super) fn is_unlimited(&self, c: &Candidate) -> bool {
        self.availability_of(c).unlimited
    }

    /// The most used live weekly limit window of the route's connection: its name,
    /// percent used and reset time (epoch seconds).
    pub(super) fn weekly_window(&self, c: &Candidate) -> Option<(String, f64, f64)> {
        let cached = self.cached_windows(c).ok()?;
        let now = self.clock_now();
        let mut best: Option<(String, f64, f64)> = None;
        for scope in policy::scopes_of(&cached) {
            let Some(windows) = scope.as_object() else {
                continue;
            };
            for (name, w) in windows {
                let weekly = name.starts_with("seven_day")
                    || name == "secondary"
                    || w["window_minutes"].as_u64() == Some(7 * 24 * 60);
                if !weekly
                    || name.contains("overage")
                    || c.engine() == "claude-agent-acp" && name == "five_hour"
                {
                    continue;
                }
                let (Some(used), Some(resets)) = (
                    w["used"]
                        .as_f64()
                        .filter(|n| n.is_finite() && (0.0..=100.0).contains(n)),
                    w["resets_at"].as_f64().filter(|t| *t > now),
                ) else {
                    continue;
                };
                // The same window-to-model association the usage ranking applies.
                let association = self.rules["quota_windows"][c.engine()]
                    .as_array()
                    .and_then(|a| a.iter().find(|v| v["window"] == *name))
                    .map(|v| &v["models"]);
                if association.is_some_and(|a| a.is_array() && !super::contains(a, c.model())) {
                    continue;
                }
                if best.as_ref().is_none_or(|(_, most, _)| used > *most) {
                    best = Some((name.clone(), used, resets));
                }
            }
        }
        best
    }

    /// The pace of a plan-limited route, from its live weekly window and the
    /// consumption the machine journal observed on its connection.
    pub(super) fn pace_of(&self, c: &Candidate, journal: &cost::Journal) -> Option<Pace> {
        let (window, used, resets_at) = self.weekly_window(c)?;
        let history = observed_daily(journal, c.connection_id(), &window);
        Some(pace(used, resets_at, self.clock_now(), history))
    }

    /// How a decision orders the candidates by plan pace, one class per candidate
    /// (lower first), or all zero when the decision does not mix unlimited and
    /// plan-limited routes:
    ///
    /// * `0`: a plan-limited route whose weekly limit is ample (or whose pace is
    ///   not known, which never demotes it), and an unlimited route when no limited
    ///   route is ample;
    /// * `1`: an unlimited route while a limited route is ample, so the paid plan
    ///   is used while it covers the work and the unlimited route takes the rest;
    /// * `2`: a plan-limited route that is not ample while an unlimited route exists.
    pub(super) fn pace_classes(&self, candidates: &[&Candidate]) -> Vec<u8> {
        let none = vec![0; candidates.len()];
        if !self.availability.any_unlimited() {
            return none;
        }
        let unlimited: Vec<bool> = candidates.iter().map(|c| self.is_unlimited(c)).collect();
        if !unlimited.iter().any(|u| *u) || unlimited.iter().all(|u| *u) {
            return none;
        }
        let journal = cost::read_journal(&self.environment.state, self.clock_now());
        let ample: Vec<Option<bool>> = candidates
            .iter()
            .zip(&unlimited)
            .map(|(c, unlimited)| {
                (!unlimited)
                    .then(|| self.pace_of(c, &journal).map(|p| p.ample()))
                    .flatten()
            })
            .collect();
        let limited_ample = candidates
            .iter()
            .zip(&unlimited)
            .zip(&ample)
            .any(|((_, unlimited), ample)| !unlimited && ample.unwrap_or(true));
        unlimited
            .iter()
            .zip(&ample)
            .map(|(unlimited, ample)| match (*unlimited, ample) {
                (true, _) => u8::from(limited_ample),
                (false, Some(false)) => 2,
                (false, _) => 0,
            })
            .collect()
    }

    /// The Settings view of what is in force now: each plan-limited connection's
    /// pace and recent use, so the owner sees why routing leans one way.
    pub(crate) fn pace_overview(&self) -> Vec<Value> {
        let now = self.clock_now();
        let journal = cost::read_journal(&self.environment.state, now);
        let mut seen = std::collections::BTreeSet::new();
        let mut rows = Vec::new();
        for c in &self.candidates {
            if !seen.insert(c.connection_id().to_owned()) {
                continue;
            }
            let Some((window, used, resets_at)) = self.weekly_window(c) else {
                continue;
            };
            let history = observed_daily(&journal, c.connection_id(), &window);
            let p = pace(used, resets_at, now, history);
            rows.push(json!({
                "engine":c.engine(),"connection":c.connection_id(),"window":window,
                "used":p.used,"remaining":p.remaining,"resetsAt":p.resets_at,
                "daysLeft":p.days_left,"dailyBudget":p.daily_budget,
                "expectedDaily":p.expected_daily,"observedDays":p.observed_days,
                "enoughToday":p.enough_today,"lastsUntilReset":p.lasts_until_reset,
                "recommendation":if p.ample(){"use_plan"}else{"prefer_unlimited"},
                "recent":recent_days(&journal, c.connection_id(), &window, now, 7)
                    .into_iter()
                    .map(|(date, used)| json!({"date":date,"used":used}))
                    .collect::<Vec<_>>(),
            }));
        }
        rows
    }

    /// The providers and models Settings offers rules for: every route that is
    /// enabled and not denied, grouped by provider, each with what is in force.
    pub(crate) fn availability_options(&self) -> Vec<Value> {
        let mut providers: BTreeMap<String, (String, Vec<Value>)> = BTreeMap::new();
        for c in self.candidates.iter().filter(|c| self.allowed(c, false)) {
            let key = provider_key(c.engine(), c.model());
            let in_force = self.availability_of(c);
            let entry = providers
                .entry(key)
                .or_insert_with(|| (c.engine().to_owned(), Vec::new()));
            if !entry.1.iter().any(|m| m["model"] == c.model()) {
                entry.1.push(json!({
                    "model":c.model(),
                    "unlimited":in_force.unlimited,
                    "open":self.window_open(c),
                }));
            }
        }
        providers
            .into_iter()
            .map(|(key, (engine, models))| json!({"provider":key,"engine":engine,"models":models}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start: &str, end: &str) -> Window {
        Window::parse(start, end).unwrap()
    }

    #[test]
    fn a_window_inside_one_day_is_half_open() {
        let w = window("09:00", "18:30");
        assert!(!w.contains(8 * 60 + 59));
        assert!(w.contains(9 * 60));
        assert!(w.contains(18 * 60 + 29));
        assert!(!w.contains(18 * 60 + 30));
    }

    #[test]
    fn a_window_that_crosses_midnight_covers_both_sides_of_it() {
        let w = window("22:00", "06:00");
        for open in [22 * 60, 23 * 60 + 59, 0, 5 * 60 + 59] {
            assert!(w.contains(open), "{open}");
        }
        for shut in [6 * 60, 12 * 60, 21 * 60 + 59] {
            assert!(!w.contains(shut), "{shut}");
        }
        assert!(window("20:00", "24:00").contains(23 * 60 + 59));
    }

    #[test]
    fn times_that_are_not_24_hour_or_never_change_are_no_window() {
        for (start, end) in [
            ("9", "18:00"),
            ("09:60", "18:00"),
            ("25:00", "18:00"),
            ("09:00", "24:01"),
            ("09:00", "09:00"),
            ("00:00", "24:00"),
            ("24:00", "06:00"),
            ("9:0", "18:00"),
            ("", "18:00"),
            ("ab:cd", "18:00"),
        ] {
            assert!(Window::parse(start, end).is_none(), "{start}-{end}");
        }
        assert!(Window::parse("9:00", "18:00").is_some());
    }

    #[test]
    fn a_provider_is_its_engine_or_the_opencode_provider_of_the_model() {
        assert_eq!(provider_key("codex-acp", "gpt-6.2-sol"), "codex-acp");
        assert_eq!(
            provider_key("opencode", "nexum/qwen-4-max"),
            "opencode/nexum"
        );
        assert_eq!(provider_key("opencode", "plain"), "opencode");
    }

    fn doc(rules: Value) -> Value {
        json!({"rules": rules})
    }

    #[test]
    fn a_providers_window_wins_over_its_models_and_unlimited_comes_from_either() {
        let a = Availability::from_value(&doc(json!([
            {"scope":"provider","target":"opencode/nexum","unlimited":true,
                "window":{"start":"08:00","end":"20:00"}},
            {"scope":"model","target":"opencode/nexum/qwen-4-max",
                "window":{"start":"00:00","end":"01:00"}},
            {"scope":"model","target":"opencode/other/m","window":{"start":"10:00","end":"11:00"}},
            {"scope":"model","target":"claude-agent-acp/opus","unlimited":true},
        ])))
        .unwrap();
        let nexum = a.effective("opencode", "nexum/qwen-4-max");
        assert!(nexum.unlimited);
        assert_eq!(nexum.window, Some(window("08:00", "20:00")));
        // A model's own window applies only when its provider has none.
        let other = a.effective("opencode", "other/m");
        assert!(!other.unlimited);
        assert_eq!(other.window, Some(window("10:00", "11:00")));
        assert!(a.effective("claude-agent-acp", "opus").unlimited);
        assert_eq!(
            a.effective("claude-agent-acp", "sonnet"),
            Effective::default()
        );
        assert!(a.any_unlimited());
    }

    #[test]
    fn slot_and_rate_limits_default_to_unlimited_and_apply_per_provider_and_model() {
        let a = Availability::from_value(&doc(json!([
            {"scope":"provider","target":"opencode/openkodo","maxSlots":20},
            {"scope":"model","target":"opencode/openkodo/kimi","rpm":30,"maxSlots":3},
            {"scope":"provider","target":"codex-acp","unlimited":true},
        ])))
        .unwrap();
        assert!(a.limits("codex-acp", "gpt").is_empty());
        assert!(a.limits("opencode", "other/m").is_empty());
        assert_eq!(
            a.limits("opencode", "openkodo/glm"),
            vec![(
                "provider:opencode/openkodo".to_owned(),
                Limits {
                    max_slots: Some(20),
                    rpm: None
                }
            )]
        );
        let both = a.limits("opencode", "openkodo/kimi");
        assert_eq!(both.len(), 2);
        assert_eq!(both[1].0, "model:opencode/openkodo/kimi");
        assert_eq!(
            both[1].1,
            Limits {
                max_slots: Some(3),
                rpm: Some(30)
            }
        );
        // A limit alone is a rule in force, and the document round-trips.
        assert_eq!(Availability::from_value(&a.document()).unwrap(), a);
        for bad in [
            json!({"scope":"provider","target":"codex-acp","maxSlots":0}),
            json!({"scope":"provider","target":"codex-acp","rpm":-1}),
            json!({"scope":"provider","target":"codex-acp","rpm":1.5}),
            json!({"scope":"provider","target":"codex-acp","maxSlots":"20"}),
        ] {
            assert_eq!(
                Availability::from_value(&doc(json!([bad])))
                    .unwrap_err()
                    .code(),
                CODE
            );
        }
    }

    #[test]
    fn an_invalid_document_is_refused_never_partly_applied() {
        let bad = [
            doc(json!([{"scope":"provider","target":"nexum","unlimited":true}])),
            doc(json!([{"scope":"provider","target":"opencode/a/b","unlimited":true}])),
            doc(json!([{"scope":"model","target":"opencode","unlimited":true}])),
            doc(json!([{"scope":"model","target":"gemini/x","unlimited":true}])),
            // Sets nothing.
            doc(json!([{"scope":"provider","target":"codex-acp"}])),
            doc(json!([{"scope":"provider","target":"codex-acp","unlimited":false,"window":null}])),
            doc(json!([{"scope":"provider","target":"codex-acp",
                "window":{"start":"09:00","end":"09:00"}}])),
            doc(json!([{"scope":"provider","target":"codex-acp",
                "window":{"start":"9am","end":"5pm"}}])),
            // The same target twice.
            doc(
                json!([{"scope":"provider","target":"codex-acp","unlimited":true},
                {"scope":"provider","target":"codex-acp","unlimited":true}]),
            ),
            json!({"rules":[],"extra":1}),
            json!({}),
        ];
        for value in bad {
            assert_eq!(
                Availability::from_value(&value).unwrap_err().code(),
                CODE,
                "{value}"
            );
        }
        assert_eq!(
            Availability::parse(Some(b"not json")).unwrap_err().code(),
            CODE
        );
        assert_eq!(Availability::parse(None).unwrap(), Availability::default());
    }

    #[test]
    fn the_document_round_trips_through_its_own_view() {
        let value = doc(json!([
            {"scope":"provider","target":"opencode/nexum","unlimited":true,
                "window":{"start":"08:00","end":"20:00"}},
            {"scope":"model","target":"codex-acp/sol","window":{"start":"22:00","end":"24:00"}},
        ]));
        let a = Availability::from_value(&value).unwrap();
        assert_eq!(a.document(), value);
    }

    #[test]
    fn local_minutes_follow_the_hosts_zone() {
        // Whatever the zone, the value is a minute of one day and moves with time.
        let a = local_minutes(1_800_000_000.0);
        let b = local_minutes(1_800_000_000.0 + 3_600.0);
        assert!(a < 1440 && b < 1440);
        assert_eq!((a + 60) % 1440, b);
    }

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn a_fresh_week_at_the_default_share_is_ample() {
        let p = pace(0.0, NOW + 7.0 * DAY, NOW, None);
        assert!(p.ample());
        assert_eq!(p.observed_days, None);
        assert!((p.expected_daily - 100.0 / 7.0).abs() < 1e-9);
        assert!((p.daily_budget - 100.0 / 7.0).abs() < 1e-9);
    }

    #[test]
    fn a_limit_that_cannot_last_to_its_reset_is_not_ample() {
        // 80% used with four days left: 20% remains, 14% a day needs 57%.
        let p = pace(80.0, NOW + 4.0 * DAY, NOW, None);
        assert!(p.enough_today && !p.lasts_until_reset && !p.ample());
        // The same position with a light observed average is ample.
        let light = pace(80.0, NOW + 4.0 * DAY, NOW, Some((4.0, 6.0)));
        assert!(light.ample());
        assert_eq!(light.observed_days, Some(6.0));
        // A heavy observed average turns a comfortable position into a tight one.
        let heavy = pace(30.0, NOW + 5.0 * DAY, NOW, Some((25.0, 6.0)));
        assert!(heavy.enough_today && !heavy.ample());
    }

    #[test]
    fn a_limit_that_cannot_cover_one_more_day_is_not_ample_even_near_its_reset() {
        let p = pace(95.0, NOW + 3_600.0, NOW, None);
        assert!(!p.enough_today && !p.ample());
        assert!((p.daily_budget - 5.0).abs() < 1e-9);
        // An idle history is no evidence of zero use: the default share applies.
        let idle = pace(95.0, NOW + 3_600.0, NOW, Some((0.0, 5.0)));
        assert_eq!(idle.observed_days, None);
        assert!(!idle.ample());
    }

    fn sample(at: f64, used: f64, resets_at: f64) -> cost::Sample {
        cost::Sample {
            at,
            since: at - 1.0,
            connection: "cn_a".into(),
            window: "seven_day".into(),
            used,
            resets_at,
        }
    }

    #[test]
    fn the_daily_average_counts_only_increases_inside_one_window_epoch() {
        let reset = NOW + 3.0 * DAY;
        let journal = cost::Journal {
            prompts: vec![],
            samples: vec![
                sample(NOW - 3.0 * DAY, 10.0, reset),
                sample(NOW - 2.0 * DAY, 25.0, reset),
                sample(NOW - 1.0 * DAY, 25.0, reset),
                sample(NOW, 40.0, reset),
                // Another connection never counts.
                cost::Sample {
                    connection: "cn_b".into(),
                    ..sample(NOW, 99.0, reset)
                },
            ],
        };
        let (average, days) = observed_daily(&journal, "cn_a", "seven_day").unwrap();
        assert!((days - 3.0).abs() < 1e-9);
        assert!((average - 10.0).abs() < 1e-9);
        // Less than a day of one epoch is no evidence.
        let short = cost::Journal {
            prompts: vec![],
            samples: vec![sample(NOW - 3_600.0, 10.0, reset), sample(NOW, 12.0, reset)],
        };
        assert_eq!(observed_daily(&short, "cn_a", "seven_day"), None);
        // A reset (another epoch) neither adds its drop nor the time across it.
        let reset_between = cost::Journal {
            prompts: vec![],
            samples: vec![
                sample(NOW - 2.0 * DAY, 90.0, NOW - DAY),
                sample(NOW - 1.0 * DAY, 5.0, NOW + 6.0 * DAY),
                sample(NOW, 19.0, NOW + 6.0 * DAY),
            ],
        };
        let (average, days) = observed_daily(&reset_between, "cn_a", "seven_day").unwrap();
        assert!((days - 1.0).abs() < 1e-9);
        assert!((average - 14.0).abs() < 1e-9);
    }
}

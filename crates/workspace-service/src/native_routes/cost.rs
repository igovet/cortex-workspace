//! Observed relative cost per model and effort, from the provider's own limit
//! consumption. No price is ever assumed.
//!
//! Two kinds of observation are appended, best effort, to a private
//! machine-level journal (`<state>/cortex/routing-cost.jsonl`, not part of any
//! project store):
//!
//! * a **prompt** record: when a prompt finished, on which connection, model and
//!   effort, and the engine-reported total tokens;
//! * a **window sample**: a weekly provider limit window's used percent and
//!   reset time, as the quota refresh observed it, with the span in which the
//!   provider's snapshot was taken: from the moment the request was sent (`s`) to
//!   the moment its response was received (`t`).
//!
//! A sample's time is not the time its request started: the provider answers
//! somewhere inside the request and no response carries its own observation time.
//! A prompt that finished inside a sample's span may or may not be in that
//! sample's percentage; a prompt before the span is in it and one after the span
//! is not.
//!
//! Calibration pairs consecutive samples of one weekly window (same reset
//! epoch, request spans in order). The window's increase is attributed to the
//! prompts that finished after the first sample's span and before the second
//! one's, but only when a single model produced them, so the attribution is exact
//! for that model. An interval is discarded when a prompt of the same connection
//! finished inside the span of either of its samples (the snapshot may have
//! preceded it or followed it, whatever model ran it); the neighbouring interval
//! that shares that sample is discarded with it. A journal line without a span
//! (written before spans were recorded) is never used.
//!
//! A model's `k` is the percent of the
//! window consumed per token. The relative cost of one prompt at an effort is
//! `k` times the mean tokens of that effort's prompts. A model without enough
//! evidence has no cost at all: selection then falls back to the ordinal
//! cold-start prior (see `auto_policy`), and the two are never mixed.
//!
//! Limits, stated plainly: percentages are quantised, polling is coarse, usage
//! outside Cortex pollutes the increase, and Codex reports the tokens of the
//! last model request while Claude reports the whole turn. The result is a
//! within-engine relative figure, a consumption share and not a price, and it
//! is per prompt, not per completed task.
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const FILE: &str = "cortex/routing-cost.jsonl";
/// Rolling evidence window.
const HORIZON_SECONDS: f64 = 14.0 * 86_400.0;
/// A model needs this many attributable intervals ...
pub const MIN_INTERVALS: usize = 8;
/// ... spread over this many distinct days ...
pub const MIN_DAYS: usize = 2;
/// ... and at least this many percentage points of observed increase, so
/// quantisation noise cannot dominate the ratio.
pub const MIN_POINTS: f64 = 5.0;
/// An effort needs this many prompts for a mean token figure.
pub const MIN_PROMPTS: usize = 8;
/// The journal is compacted past this size.
const COMPACT_BYTES: u64 = 1 << 20;
/// Resets within this many seconds are the same window epoch.
const SAME_EPOCH: f64 = 120.0;

static JOURNAL: Mutex<()> = Mutex::new(());
static STATE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The machine state root the journal lives under, set by the route provider
/// that knows its environment (the session driver has no environment of its own).
pub fn bind_state(state: &Path) {
    if let Ok(mut s) = STATE.lock() {
        *s = Some(state.to_path_buf());
    }
}

pub fn bound_state() -> Option<PathBuf> {
    STATE.lock().ok().and_then(|s| s.clone())
}

/// The route a session runs on, as the journal records it.
#[derive(Clone, Debug, PartialEq)]
pub struct Subject {
    connection: String,
    engine: String,
    model: String,
    effort: String,
}

impl Subject {
    /// `None` when the route has no concrete effort: such a prompt has no
    /// effort to attribute a cost to.
    pub fn new(connection: &str, engine: &str, model: &str, effort: Option<&str>) -> Option<Self> {
        let effort = effort.filter(|e| !e.is_empty())?;
        Some(Self {
            connection: connection.into(),
            engine: engine.into(),
            model: model.into(),
            effort: effort.into(),
        })
    }
    /// Journal one finished prompt, when the machine state root is known.
    pub fn record(&self, tokens: u64) {
        if let Some(state) = bound_state() {
            record_prompt(
                &state,
                &Prompt {
                    at: now(),
                    connection: self.connection.clone(),
                    engine: self.engine.clone(),
                    model: self.model.clone(),
                    effort: self.effort.clone(),
                    tokens,
                },
            );
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub at: f64,
    pub connection: String,
    pub engine: String,
    pub model: String,
    pub effort: String,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// When the response was received: the latest the provider's snapshot can be.
    pub at: f64,
    /// When the request was sent: the earliest the provider's snapshot can be.
    pub since: f64,
    pub connection: String,
    pub window: String,
    pub used: f64,
    pub resets_at: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Journal {
    pub prompts: Vec<Prompt>,
    pub samples: Vec<Sample>,
}

/// Calibrated relative costs: `(engine, model, effort)` to consumption share.
#[derive(Clone, Debug, Default)]
pub struct CostTable {
    costs: BTreeMap<(String, String, String), f64>,
    /// Calibrated models: attributable intervals behind each `k`.
    evidence: BTreeMap<(String, String), usize>,
}

impl CostTable {
    pub fn cost(&self, engine: &str, model: &str, effort: &str) -> Option<f64> {
        self.costs
            .get(&(engine.into(), model.into(), effort.into()))
            .copied()
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.costs.is_empty()
    }
    /// Attributable intervals behind a model's calibration (0: uncalibrated).
    #[cfg(test)]
    pub fn intervals(&self, engine: &str, model: &str) -> usize {
        self.evidence
            .get(&(engine.into(), model.into()))
            .copied()
            .unwrap_or(0)
    }
}

fn weekly(window: &str) -> bool {
    window.starts_with("seven_day") || window == "secondary"
}

fn path(state: &Path) -> PathBuf {
    state.join(FILE)
}

fn append(state: &Path, line: &Value) {
    let Ok(_guard) = JOURNAL.lock() else { return };
    let file = path(state);
    if let Some(parent) = file.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&file)
    else {
        return;
    };
    let _ = writeln!(f, "{line}");
    if f.metadata().is_ok_and(|m| m.len() > COMPACT_BYTES) {
        drop(f);
        compact(&file);
    }
}

/// Rewrite the journal with only the evidence inside the rolling window.
fn compact(file: &Path) {
    let Some(text) = std::fs::read_to_string(file).ok() else {
        return;
    };
    let cutoff = now() - HORIZON_SECONDS;
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            serde_json::from_str::<Value>(l)
                .ok()
                .and_then(|v| v["t"].as_f64())
                .is_some_and(|t| t >= cutoff)
        })
        .collect();
    let temporary = file.with_extension("jsonl.tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        for line in kept {
            writeln!(f, "{line}")?;
        }
        f.sync_all()?;
        std::fs::rename(&temporary, file)
    };
    if write().is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Record one finished prompt. Best effort: a failure never affects the turn.
pub fn record_prompt(state: &Path, p: &Prompt) {
    if p.tokens == 0 || p.effort.is_empty() {
        return;
    }
    append(
        state,
        &json!({"k":"p","t":p.at,"c":p.connection,"e":p.engine,"m":p.model,"f":p.effort,"n":p.tokens}),
    );
}

/// Record the weekly windows one quota response newly supplied (`windows`: one
/// entry per window with `used` and `resets_at`, never a window the cache merely
/// kept). The provider took its snapshot somewhere between `since` (the request was
/// sent) and `at` (the response was received); neither is a point observation, so
/// the sample keeps both and calibration treats prompts inside the span as ambiguous.
pub fn record_windows(state: &Path, connection: &str, windows: &Value, since: f64, at: f64) {
    let Some(map) = windows.as_object() else {
        return;
    };
    if !(since.is_finite() && at.is_finite() && since <= at) {
        return;
    }
    for (name, w) in map {
        let weekly = weekly(name) || w["window_minutes"].as_u64() == Some(7 * 24 * 60);
        if !weekly || name.contains("overage") {
            continue;
        }
        let (Some(used), Some(resets)) = (w["used"].as_f64(), w["resets_at"].as_f64()) else {
            continue;
        };
        if !(0.0..=100.0).contains(&used) {
            continue;
        }
        append(
            state,
            &json!({"k":"s","t":at,"s":since,"c":connection,"w":name,"u":used,"r":resets}),
        );
    }
}

/// Read the journal, tolerating damaged lines and ignoring evidence older than
/// the rolling window. An absent journal is empty.
pub fn read_journal(state: &Path, at: f64) -> Journal {
    let mut text = String::new();
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path(state))
        .and_then(|f| f.take(8 << 20).read_to_string(&mut text));
    let mut journal = Journal::default();
    if opened.is_err() {
        return journal;
    }
    let cutoff = at - HORIZON_SECONDS;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(t) = v["t"].as_f64().filter(|t| *t >= cutoff) else {
            continue;
        };
        let text = |k: &str| v[k].as_str().map(str::to_owned);
        match v["k"].as_str() {
            Some("p") => {
                if let (Some(c), Some(e), Some(m), Some(f), Some(n)) =
                    (text("c"), text("e"), text("m"), text("f"), v["n"].as_u64())
                {
                    journal.prompts.push(Prompt {
                        at: t,
                        connection: c,
                        engine: e,
                        model: m,
                        effort: f,
                        tokens: n,
                    });
                }
            }
            Some("s") => {
                // A line without a valid span predates span recording: its time was
                // the request start, so it is no usable observation.
                if let (Some(c), Some(w), Some(u), Some(r), Some(since)) = (
                    text("c"),
                    text("w"),
                    v["u"].as_f64(),
                    v["r"].as_f64(),
                    v["s"].as_f64().filter(|s| s.is_finite() && *s <= t),
                ) {
                    journal.samples.push(Sample {
                        at: t,
                        since,
                        connection: c,
                        window: w,
                        used: u,
                        resets_at: r,
                    });
                }
            }
            _ => {}
        }
    }
    journal
}

/// Load and calibrate. Absent or thin evidence yields an empty table.
pub fn load(state: &Path, at: f64) -> CostTable {
    calibrate(&read_journal(state, at))
}

type Cached = (PathBuf, Option<std::time::SystemTime>, u64, f64, CostTable);
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
/// A cached table is reused this long unless the journal changed on disk.
const CACHE_SECONDS: f64 = 60.0;

/// The calibrated table for route decisions, cached per journal state so a
/// burst of decisions reads and calibrates the journal once.
pub fn table(state: &Path) -> CostTable {
    let at = now();
    let meta = std::fs::metadata(path(state)).ok();
    let stamp = (
        meta.as_ref().and_then(|m| m.modified().ok()),
        meta.as_ref().map_or(0, |m| m.len()),
    );
    if let Ok(cache) = CACHE.lock() {
        if let Some((p, modified, len, loaded, table)) = cache.as_ref() {
            if p == state && (*modified, *len) == stamp && at - loaded < CACHE_SECONDS {
                return table.clone();
            }
        }
    }
    let table = load(state, at);
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((state.to_path_buf(), stamp.0, stamp.1, at, table.clone()));
    }
    table
}

/// One attributable interval of a single model.
struct Interval {
    points: f64,
    tokens: u64,
    day: i64,
}

pub fn calibrate(journal: &Journal) -> CostTable {
    let mut windows: BTreeMap<(&str, &str), Vec<&Sample>> = BTreeMap::new();
    for s in &journal.samples {
        windows
            .entry((&s.connection, &s.window))
            .or_default()
            .push(s);
    }
    let mut intervals: BTreeMap<(String, String), Vec<Interval>> = BTreeMap::new();
    for ((connection, _), mut samples) in windows {
        samples.sort_by(|a, b| a.at.total_cmp(&b.at));
        for pair in samples.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let points = b.used - a.used;
            if (a.resets_at - b.resets_at).abs() > SAME_EPOCH || points <= 0.0 {
                continue;
            }
            // Overlapping requests: the order of the two snapshots is unknown.
            if b.since < a.at {
                continue;
            }
            // Snapshot `a` lies in `[a.since, a.at]` and `b` in `[b.since, b.at]`. A
            // prompt before a span is in that snapshot, one after it is not, and one
            // inside it may be either: the interval is then unattributable.
            let mut inside: Vec<&Prompt> = Vec::new();
            let mut ambiguous = false;
            for p in journal
                .prompts
                .iter()
                .filter(|p| p.connection == connection)
            {
                if (p.at > a.since && p.at <= a.at) || (p.at > b.since && p.at <= b.at) {
                    ambiguous = true;
                    break;
                }
                if p.at > a.at && p.at <= b.since {
                    inside.push(p);
                }
            }
            if ambiguous {
                continue;
            }
            let models: BTreeSet<(&str, &str)> = inside
                .iter()
                .map(|p| (p.engine.as_str(), p.model.as_str()))
                .collect();
            let tokens: u64 = inside.iter().map(|p| p.tokens).sum();
            if models.len() != 1 || tokens == 0 {
                continue;
            }
            let (engine, model) = models.into_iter().next().unwrap();
            intervals
                .entry((engine.to_owned(), model.to_owned()))
                .or_default()
                .push(Interval {
                    points,
                    tokens,
                    day: (b.at / 86_400.0).floor() as i64,
                });
        }
    }
    let mut table = CostTable::default();
    for ((engine, model), list) in intervals {
        let points: f64 = list.iter().map(|i| i.points).sum();
        let tokens: u64 = list.iter().map(|i| i.tokens).sum();
        let days: BTreeSet<i64> = list.iter().map(|i| i.day).collect();
        if list.len() < MIN_INTERVALS || days.len() < MIN_DAYS || points < MIN_POINTS || tokens == 0
        {
            continue;
        }
        let k = points / tokens as f64;
        table
            .evidence
            .insert((engine.clone(), model.clone()), list.len());
        let mut per_effort: BTreeMap<&str, (u64, usize)> = BTreeMap::new();
        for p in journal
            .prompts
            .iter()
            .filter(|p| p.engine == engine && p.model == model)
        {
            let e = per_effort.entry(&p.effort).or_default();
            e.0 += p.tokens;
            e.1 += 1;
        }
        for (effort, (sum, n)) in per_effort {
            if n >= MIN_PROMPTS {
                table.costs.insert(
                    (engine.clone(), model.clone(), effort.to_owned()),
                    k * sum as f64 / n as f64,
                );
            }
        }
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: f64 = 86_400.0;
    const BASE: f64 = 1_800_000_000.0;

    fn prompt(at: f64, model: &str, effort: &str, tokens: u64) -> Prompt {
        Prompt {
            at,
            connection: "cn_a".into(),
            engine: "codex-acp".into(),
            model: model.into(),
            effort: effort.into(),
            tokens,
        }
    }
    /// An instantaneous observation: the snapshot is known to be at `at`.
    fn sample(at: f64, used: f64, resets: f64) -> Sample {
        span(at, at, used, resets)
    }
    /// A response requested at `since` and received at `at`.
    fn span(since: f64, at: f64, used: f64, resets: f64) -> Sample {
        Sample {
            at,
            since,
            connection: "cn_a".into(),
            window: "secondary".into(),
            used,
            resets_at: resets,
        }
    }
    /// `n` intervals over two days; every interval one model, 10k tokens per
    /// prompt at the effort and 0.5 points of the window consumed per interval.
    fn journal(model: &str, effort: &str, n: usize, tokens: u64, points: f64) -> Journal {
        let mut j = Journal::default();
        let resets = BASE + 7.0 * DAY;
        let mut used = 10.0;
        j.samples.push(sample(BASE, used, resets));
        for i in 0..n {
            let t = BASE + (i as f64 + 1.0) * DAY / (n as f64 / 2.0);
            j.prompts.push(prompt(t - 5.0, model, effort, tokens));
            used += points;
            j.samples.push(sample(t, used, resets));
        }
        j
    }

    #[test]
    fn enough_attributable_intervals_give_a_relative_cost() {
        // 10 intervals, 1000 tokens and 1 point each: k = 0.001 points per token.
        let table = calibrate(&journal("sol", "xhigh", 10, 1000, 1.0));
        let cost = table.cost("codex-acp", "sol", "xhigh").unwrap();
        assert!((cost - 1.0).abs() < 1e-9, "{cost}");
        assert_eq!(table.intervals("codex-acp", "sol"), 10);
        // An effort without observations stays unknown.
        assert_eq!(table.cost("codex-acp", "sol", "low"), None);
        // Another model stays unknown too.
        assert_eq!(table.cost("codex-acp", "astra", "xhigh"), None);
    }

    #[test]
    fn a_costlier_effort_shows_in_the_cost_through_its_tokens() {
        let mut j = journal("sol", "medium", 10, 1000, 1.0);
        // Extra prompts at xhigh burn four times the tokens, in the same intervals.
        for (i, s) in j.samples.clone().iter().enumerate().skip(1) {
            j.prompts.push(prompt(s.at - 1.0, "sol", "xhigh", 4000));
            j.samples[i].used += i as f64 * 3.0;
        }
        let table = calibrate(&j);
        let medium = table.cost("codex-acp", "sol", "medium");
        let xhigh = table.cost("codex-acp", "sol", "xhigh");
        assert!(medium.is_some() && xhigh.is_some());
        assert!(xhigh.unwrap() > medium.unwrap());
    }

    #[test]
    fn thin_evidence_is_unknown_never_zero() {
        // Too few intervals.
        assert!(calibrate(&journal("sol", "high", MIN_INTERVALS - 1, 1000, 1.0)).is_empty());
        // Too little observed increase (quantisation noise).
        assert!(calibrate(&journal("sol", "high", 10, 1000, 0.1)).is_empty());
        // One day only.
        let mut one_day = Journal::default();
        let resets = BASE + 7.0 * DAY;
        one_day.samples.push(sample(BASE, 10.0, resets));
        for i in 0..10 {
            let t = BASE + 100.0 * (i as f64 + 1.0);
            one_day.prompts.push(prompt(t - 5.0, "sol", "high", 1000));
            one_day.samples.push(sample(t, 11.0 + i as f64, resets));
        }
        assert!(calibrate(&one_day).is_empty());
        // No samples at all.
        assert!(calibrate(&Journal::default()).is_empty());
    }

    #[test]
    fn a_window_reset_and_mixed_models_never_form_an_interval() {
        let mut j = journal("sol", "high", 10, 1000, 1.0);
        // Move every second sample to another reset epoch: its intervals vanish.
        for (i, s) in j.samples.iter_mut().enumerate() {
            if i % 2 == 1 {
                s.resets_at += 7.0 * DAY;
            }
        }
        assert!(calibrate(&j).is_empty());
        // A second model inside each interval makes the attribution ambiguous.
        let mut mixed = journal("sol", "high", 10, 1000, 1.0);
        for s in mixed.samples.clone().iter().skip(1) {
            mixed
                .prompts
                .push(prompt(s.at - 2.0, "sonnet", "high", 1000));
        }
        assert!(calibrate(&mixed).is_empty());
        // A decrease (a reset inside the interval) is skipped.
        let mut down = journal("sol", "high", 10, 1000, -1.0);
        down.samples[0].used = 90.0;
        assert!(calibrate(&down).is_empty());
    }

    #[test]
    fn the_journal_round_trips_and_ignores_damage_and_old_evidence() {
        let dir = std::env::temp_dir().join(format!("cost-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let at = now();
        record_prompt(&dir, &prompt(at - 10.0, "sol", "high", 500));
        record_prompt(&dir, &prompt(at - 20.0 * DAY, "sol", "high", 500));
        record_prompt(&dir, &prompt(at, "sol", "", 500));
        record_prompt(&dir, &prompt(at, "sol", "high", 0));
        record_windows(
            &dir,
            "cn_a",
            &json!({"seven_day":{"used":12.0,"resets_at":at + 1000.0},
                "five_hour":{"used":1.0,"resets_at":at+10.0},
                "seven_day_overage":{"used":3.0,"resets_at":at+10.0},
                "secondary":{"used":200.0,"resets_at":at+10.0}}),
            at - 2.0,
            at,
        );
        // A line without a span predates span recording; one whose span ends before it
        // starts is damaged. Neither is evidence.
        let line = |extra: Value| {
            let mut v = json!({"k":"s","t":at,"c":"cn_a","w":"seven_day","u":13.0,"r":at + 1000.0});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v
        };
        for v in [
            line(json!({})),
            line(json!({"s":at + 1.0})),
            line(json!({"s":"x"})),
        ] {
            std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(FILE))
                .and_then(|mut f| writeln!(f, "{v}"))
                .unwrap();
        }
        // A span that ends before it starts is never written.
        record_windows(
            &dir,
            "cn_a",
            &json!({"seven_day":{"used":14.0,"resets_at":at + 1000.0}}),
            at,
            at - 1.0,
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(FILE))
            .and_then(|mut f| writeln!(f, "not json"))
            .unwrap();
        let j = read_journal(&dir, at);
        assert_eq!(j.prompts.len(), 1);
        assert_eq!(j.samples.len(), 1);
        assert_eq!(j.samples[0].window, "seven_day");
        // Times are journaled to the microsecond, whatever the clock's fraction.
        assert!((j.samples[0].since - (at - 2.0)).abs() < 1e-5);
        assert!((j.samples[0].at - at).abs() < 1e-5);
        let mode = std::fs::metadata(dir.join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        assert!(load(&dir.join("absent"), at).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How a poll's sample is stamped: the request start (the former producer), the
    /// receipt only, or the whole span (the producer now).
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stamp {
        RequestStart,
        Receipt,
        Span,
    }

    fn poll(stamp: Stamp, since: f64, at: f64, used: f64, resets: f64) -> Sample {
        match stamp {
            Stamp::RequestStart => sample(since, used, resets),
            Stamp::Receipt => sample(at, used, resets),
            Stamp::Span => span(since, at, used, resets),
        }
    }

    /// Eight cycles, every 8 hours, of one authenticated poll whose response is
    /// delayed by five seconds across an Astra completion, with a Sol completion
    /// before or after it. Each Sol and each Astra prompt costs one point and the
    /// weekly window moves only when the provider's snapshot includes it.
    ///
    /// `snapshot_at_end`: the provider answers at the end of the request, so the
    /// Astra completion that happened while the request was in flight is already in
    /// the percentage (the snapshot is after it); otherwise it answers at the start
    /// and the percentage does not include it (the snapshot is before it).
    fn delayed(stamp: Stamp, snapshot_at_end: bool) -> Journal {
        let mut j = Journal::default();
        let resets = BASE + 7.0 * DAY;
        let mut used = 10.0;
        j.samples
            .push(poll(stamp, BASE - 1000.0, BASE - 995.0, used, resets));
        for i in 0..8 {
            let t = BASE + i as f64 * 8.0 * 3600.0;
            // Astra finishes inside the request that runs from t+200 to t+205.
            j.prompts.push(prompt(t + 202.0, "astra", "medium", 1000));
            if snapshot_at_end {
                // Sol finished before the request. The snapshot, at its end, holds both
                // points; the next request sees nothing new.
                j.prompts.push(prompt(t + 100.0, "sol", "xhigh", 1000));
                used += 2.0;
                j.samples
                    .push(poll(stamp, t + 200.0, t + 205.0, used, resets));
                j.samples
                    .push(poll(stamp, t + 400.0, t + 401.0, used, resets));
            } else {
                // Sol finishes after the response. The snapshot, at the start of the
                // request, holds neither point; the next request holds both.
                j.prompts.push(prompt(t + 300.0, "sol", "xhigh", 1000));
                j.samples
                    .push(poll(stamp, t + 200.0, t + 205.0, used, resets));
                used += 2.0;
                j.samples
                    .push(poll(stamp, t + 400.0, t + 401.0, used, resets));
            }
        }
        j
    }

    /// A delayed response crossing two models' completions: the provider's snapshot
    /// is somewhere in the request and no response says where, so the earlier
    /// producer's request-start stamp and a receipt-only stamp each misattribute one
    /// ordering to a single model, while the span discards both.
    #[test]
    fn a_delayed_response_never_attributes_the_models_it_crossed() {
        for snapshot_at_end in [true, false] {
            for stamp in [Stamp::RequestStart, Stamp::Receipt] {
                let table = calibrate(&delayed(stamp, snapshot_at_end));
                // Exactly the ordering the stamp cannot see is attributed to Sol,
                // whose interval carries Astra's point too.
                let wrong = matches!(
                    (stamp, snapshot_at_end),
                    (Stamp::RequestStart, true) | (Stamp::Receipt, false)
                );
                assert_eq!(
                    table.intervals("codex-acp", "sol"),
                    if wrong { 8 } else { 0 },
                    "{stamp:?} snapshot_at_end={snapshot_at_end}"
                );
                if wrong {
                    // Two points per interval over 1000 tokens: twice Sol's true cost.
                    let cost = table.cost("codex-acp", "sol", "xhigh").unwrap();
                    assert!((cost - 2.0).abs() < 1e-9, "{cost}");
                }
            }
            // The span keeps no interval of either model.
            let table = calibrate(&delayed(Stamp::Span, snapshot_at_end));
            assert!(table.is_empty(), "snapshot_at_end={snapshot_at_end}");
            assert_eq!(table.intervals("codex-acp", "sol"), 0);
            assert_eq!(table.intervals("codex-acp", "astra"), 0);
        }
    }

    /// The same delay with one model, completions clear of every request: the
    /// intervals are attributable and the model calibrates at the threshold.
    fn single_model(n: usize, stamp: Stamp) -> Journal {
        let mut j = Journal::default();
        let resets = BASE + 7.0 * DAY;
        let mut used = 10.0;
        j.samples.push(poll(stamp, BASE, BASE + 5.0, used, resets));
        for i in 0..n {
            let t = BASE + (i as f64 + 1.0) * 8.0 * 3600.0;
            j.prompts.push(prompt(t + 100.0, "sol", "xhigh", 1000));
            used += 1.0;
            j.samples
                .push(poll(stamp, t + 200.0, t + 205.0, used, resets));
        }
        j
    }

    #[test]
    fn a_single_model_with_delayed_responses_crosses_the_calibration_threshold() {
        for stamp in [Stamp::RequestStart, Stamp::Receipt, Stamp::Span] {
            assert!(
                calibrate(&single_model(MIN_INTERVALS - 1, stamp)).is_empty(),
                "{stamp:?}"
            );
            let table = calibrate(&single_model(MIN_INTERVALS, stamp));
            assert_eq!(
                table.intervals("codex-acp", "sol"),
                MIN_INTERVALS,
                "{stamp:?}"
            );
            // One point per 1000 tokens: k = 0.001, so one prompt costs 1.0.
            let cost = table.cost("codex-acp", "sol", "xhigh").unwrap();
            assert!((cost - 1.0).abs() < 1e-9, "{stamp:?} {cost}");
        }
    }

    /// A prompt inside a span is ambiguous whatever model ran it, so even one model's
    /// completion during the request leaves that sample's two intervals unattributed;
    /// the span edges themselves are not ambiguous: a prompt at the moment the
    /// request was sent is in the snapshot, one at the moment it was received is not.
    #[test]
    fn a_prompt_inside_a_span_is_ambiguous_and_the_edges_are_not() {
        let build = |prompt_at: f64| {
            let mut j = single_model(MIN_INTERVALS, Stamp::Span);
            // Replace the first cycle's prompt (t+100) with one at `prompt_at`, relative to its poll.
            let t = BASE + 8.0 * 3600.0;
            j.prompts[0].at = t + prompt_at;
            j
        };
        // Inside the request (200..205): ambiguous for the two intervals that share the
        // sample, so the model falls below the threshold.
        for inside in [201.0, 205.0] {
            let table = calibrate(&build(inside));
            assert!(table.is_empty(), "{inside}: two intervals lost");
        }
        // At the instant the request was sent, or any time before: in the snapshot, not ambiguous.
        let table = calibrate(&build(200.0));
        assert_eq!(table.intervals("codex-acp", "sol"), MIN_INTERVALS);
        // After the response: not in this snapshot, so the first interval has no prompt
        // left (and is skipped) and its prompt joins the next one.
        let table = calibrate(&build(206.0));
        assert!(table.is_empty());
    }

    /// Overlapping requests have no known order of snapshots: no interval.
    #[test]
    fn overlapping_requests_form_no_interval() {
        let mut j = single_model(MIN_INTERVALS, Stamp::Span);
        for s in j.samples.iter_mut().skip(1) {
            // Every request starts before the previous response was received.
            s.since -= 600.0 + 8.0 * 3600.0;
        }
        j.samples.sort_by(|a, b| a.at.total_cmp(&b.at));
        assert!(calibrate(&j).is_empty());
    }
}

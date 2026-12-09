//! Free, model-less plan-window reads that keep the usage cache current.
//!
//! - Claude: the Claude Code CLI's own local `/usage` command. Its JSON is trusted
//!   only when it proves no model ran (`local_command: "usage"`, `num_turns: 0`,
//!   `total_cost_usd: 0`, zero tokens). Only exact `Current week (...)` lines with
//!   a percentage and a UTC reset become windows: `all models` is `seven_day`,
//!   `Fable` is `seven_day_fable`.
//! - Codex: the Codex app server's `account/rateLimits/read` account request,
//!   which starts no thread or turn. Its `primary`/`secondary` windows keep the
//!   rollout names and fields.
//!
//! Anything else leaves every window as it was; an unparseable window reports
//! nothing, never a guess or zero. [`refresh`] runs a read at most once per
//! connection per [`REFRESH_AFTER_SECONDS`] (failures included) under a
//! nonblocking per-connection lock, and writes the private
//! `<state>/cortex/quota/<id>.json` cache that display and routing read.
//!
//! Who asks for a read: a settings read and every route selection
//! (`native_routes::credit_renewal`, called from `RouteResolver::load_with_rules`)
//! start one background pass of the due connections, so credit evidence that routing
//! relies on is renewed by routing itself, not only while a Settings screen is open,
//! by the Workspace service and by the ACP stdio agent alike (they share each
//! connection's cache, probe and lock). A routing *decision* additionally reads, on
//! its own thread and within one bounded wait, the eligible connections whose
//! covering credits expired by age; Settings never waits. Credit state older than
//! [`CREDITS_MAX_AGE_SECONDS`] is unknown.
//!
//! Windows and credits are separate observations of one response. The cost journal
//! receives only the weekly windows a response newly supplied (see
//! [`merge_observed`]); a window the cache merely kept is never a new sample.
//!
//! Two clocks, never one. A read is *scheduled* at the time the caller passes in
//! (`started`): it decides whether the connection is due and is what the probe
//! record (the cadence and the backoff after a failure) keeps. The provider's
//! snapshot, though, is taken somewhere between that moment and the moment the
//! response is *received*, and no response carries its own observation time. The
//! cache therefore stamps an accepted window with the receipt time, never with the
//! request start, and the cost journal keeps the whole span (see
//! `native_routes::cost`), so a prompt that finished while the request was in
//! flight is never attributed to either side of the snapshot. An older observation
//! stands against a response unless the response provably followed it: one that
//! the cache holds from after the request was sent is not replaced.
use crate::native_routes::read;
use cortex_core::{
    store::locks::{open_private, private_directory, AccessLock},
    CoreError, CoreResult,
};
use serde_json::{json, Map, Value};
use std::{io::Write, path::Path, time::Duration};

/// A connection's plan windows are read again only after this many seconds.
pub const REFRESH_AFTER_SECONDS: f64 = 300.0;
/// Largest accepted output of one read.
pub const MAX_OUTPUT: usize = 1024 * 1024;
const DAY: f64 = 86_400.0;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
/// Windows of one trusted read, by cache name (`{"used","resets_at"[,"window_minutes"]}`).
pub type Windows = Map<String, Value>;

/// What one [`refresh`] call did.
#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// Checked less than [`REFRESH_AFTER_SECONDS`] ago; nothing was run.
    Fresh,
    /// Another refresh of this connection holds the lock; nothing was run.
    Busy,
    /// The read was run (or could not be); `ok` says whether its output was trusted.
    Checked { ok: bool },
    /// The read was cut short by its caller (a host that is shutting down) before it
    /// answered. It observed nothing and says nothing about the connection, so no probe
    /// is recorded: the next reader, in this process or another, is not held off by a
    /// failure that never happened.
    Abandoned,
}

fn zero(v: &Value) -> bool {
    v.as_f64() == Some(0.0)
}

/// The windows of one Claude CLI JSON result, or `None` when the result is not a
/// proven free local `/usage` run or its windows are ambiguous.
pub fn parse_claude(stdout: &[u8], now: f64) -> Option<Windows> {
    if stdout.len() > MAX_OUTPUT || !now.is_finite() {
        return None;
    }
    let v: Value = serde_json::from_slice(stdout).ok()?;
    let usage = v["usage"].as_object()?;
    let free = v["type"] == "result"
        && v["subtype"] == "success"
        && v["is_error"] == false
        && v["local_command"] == "usage"
        && v["num_turns"].as_u64() == Some(0)
        && zero(&v["total_cost_usd"])
        && [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .all(|k| usage.get(*k).is_some_and(zero))
        && v.get("duration_api_ms").is_none_or(zero)
        && v.get("modelUsage")
            .is_none_or(|m| m.as_object().is_some_and(Map::is_empty));
    if !free {
        return None;
    }
    parse_claude_text(v["result"].as_str()?, now)
}

/// Window name of one `Current week (<scope>)` label: exact `all models`, or a
/// plain model name such as `Fable`.
fn window_name(scope: &str) -> Option<String> {
    if scope == "all models" {
        return Some("seven_day".into());
    }
    let words: Vec<_> = scope.split(' ').collect();
    let plain = scope.len() <= 32
        && scope.starts_with(|c: char| c.is_ascii_uppercase())
        && words
            .iter()
            .all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric()));
    plain.then(|| format!("seven_day_{}", words.join("_").to_ascii_lowercase()))
}

/// Exact weekly lines of the `/usage` text. Other lines (the session window,
/// tips) are ignored. `None` when a window is reported twice.
pub fn parse_claude_text(text: &str, now: f64) -> Option<Windows> {
    let line = regex::Regex::new(concat!(
        r"^Current week \(([^()]{1,32})\): (\d{1,3}(?:\.\d{1,2})?)% used · ",
        r"resets ([A-Z][a-z]{2}) (\d{1,2}), (\d{1,2})(?::(\d{2}))?(am|pm) \(UTC\)$"
    ))
    .unwrap();
    let mut windows = Map::new();
    for raw in text.lines() {
        let Some(c) = line.captures(raw.trim()) else {
            continue;
        };
        let Some(name) = window_name(&c[1]) else {
            continue;
        };
        if windows.contains_key(&name) {
            return None;
        }
        let used: f64 = c[2].parse().ok()?;
        let minute = c.get(6).map_or(Some(0), |m| m.as_str().parse().ok())?;
        let reset = reset_time(
            &c[3],
            c[4].parse().ok()?,
            c[5].parse().ok()?,
            minute,
            &c[7],
            now,
        );
        if let (true, Some(reset)) = ((0.0..=100.0).contains(&used), reset) {
            windows.insert(name, json!({"used":used,"resets_at":reset}));
        }
    }
    Some(windows)
}

/// Reserved key of a parsed read: the names of windows the response carried but
/// that were unreadable. Never written to the cache; [`merge`] keeps the older
/// cached value of those windows instead of removing them.
pub const UNREADABLE: &str = "unreadable";

/// Reserved key of a parsed read that carried a recognizable credit observation
/// but no rate-limit window snapshot (neither `primary` nor `secondary`). Never
/// written to the cache; [`merge`] then updates credit state only and removes no
/// window, because such a response says nothing about which windows still exist.
pub const CREDITS_ONLY: &str = "credits_only";

/// Authenticated credit state older than this many seconds is unknown (it never
/// covers a route). It is a multiple of the refresh cadence, so a few missed
/// refreshes do not drop a still-current observation, while a provider that stops
/// reporting credits cannot leave a stale unlimited state standing.
pub const CREDITS_MAX_AGE_SECONDS: f64 = 3.0 * REFRESH_AFTER_SECONDS;

/// The credit observation of one bucket as the cache and the routing policy read
/// it (rollout names): the flags (and balance) as reported, or an explicit unknown
/// marker for a null or malformed object.
fn codex_credits(credits: &Value) -> Value {
    let flag = |camel: &str, snake: &str| credits[camel].as_bool().or(credits[snake].as_bool());
    match (
        flag("hasCredits", "has_credits"),
        flag("unlimited", "unlimited"),
    ) {
        (Some(has), Some(unlimited)) if credits.is_object() => {
            let mut seen = json!({"has_credits":has,"unlimited":unlimited});
            if credits["balance"].is_string() || credits["balance"].is_number() {
                seen["balance"] = credits["balance"].clone();
            }
            seen
        }
        _ => json!({"unknown":true}),
    }
}

/// One window of a Codex bucket: used percent, duration and reset, or `None` when
/// any of them is present but unreadable.
fn codex_window(w: &Value) -> Option<(u64, Value, Option<f64>)> {
    let used = w["usedPercent"].as_u64().filter(|n| *n <= 100)?;
    let minutes = match &w["windowDurationMins"] {
        Value::Null => Value::Null,
        m => json!(m.as_u64().filter(|n| *n > 0)?),
    };
    let reset = match &w["resetsAt"] {
        Value::Null => None,
        r => Some(r.as_i64()? as f64),
    };
    Some((used, minutes, reset))
}

/// The windows of one Codex app-server `account/rateLimits/read` response, or
/// `None` for an error or any shape other than the documented one.
///
/// The response and its scope are validated as a whole; an unreadable window is
/// then dropped on its own (listed under [`UNREADABLE`]), so a valid live sibling
/// is never erased by it. The bucket's `credits` object, when the key is present,
/// is returned as the `credits` entry (an explicit unknown for null or malformed);
/// an omitted key returns none. It is an observation of its own, independent of
/// the windows: a response whose present windows are all unreadable says nothing
/// about any window (it is returned as [`CREDITS_ONLY`], so the cache keeps every
/// window) but still carries its explicit credit state; without a `credits` key it
/// is refused.
pub fn parse_codex(response: &Value, now: f64) -> Option<Windows> {
    // The app server answers `{"id","result"}`; a `jsonrpc` member, when present, must be 2.0.
    if response["id"] != 2
        || response.get("jsonrpc").is_some_and(|v| v != "2.0")
        || response.get("error").is_some()
        || !now.is_finite()
    {
        return None;
    }
    let limits = response["result"]["rateLimits"].as_object()?;
    if !limits
        .get("limitId")
        .is_none_or(|id| id.is_null() || id == "codex")
    {
        return None;
    }
    // A bucket is a recognizable snapshot only when it names a window or credits.
    // Anything else (an empty object, unknown keys) is no observation at all: it
    // never reaches the cache, so it cannot remove a window.
    let has_windows = ["primary", "secondary"]
        .iter()
        .any(|n| limits.contains_key(*n));
    if !has_windows && !limits.contains_key("credits") {
        return None;
    }
    let mut windows = Map::new();
    let (mut readable, mut unreadable) = (0, Vec::new());
    for name in ["primary", "secondary"] {
        let w = match limits.get(name) {
            None | Some(Value::Null) => continue,
            Some(w) => w,
        };
        let Some((used, minutes, reset)) = codex_window(w) else {
            unreadable.push(json!(name));
            continue;
        };
        readable += 1;
        // A window already over is not reported; its replacement is unknown.
        if reset.is_some_and(|r| r <= now) {
            continue;
        }
        windows.insert(
            name.into(),
            json!({"used":used as f64,"resets_at":reset,"window_minutes":minutes}),
        );
    }
    if readable == 0 && !unreadable.is_empty() {
        // No window of this response can be read, so it cannot say which windows
        // exist; the credit field of the recognized scope is still its observation.
        let credits = codex_credits(limits.get("credits")?);
        let mut only = Map::new();
        only.insert("credits".into(), credits);
        only.insert(CREDITS_ONLY.into(), Value::Bool(true));
        return Some(only);
    }
    if !unreadable.is_empty() {
        windows.insert(UNREADABLE.into(), Value::Array(unreadable));
    }
    if let Some(credits) = limits.get("credits") {
        windows.insert("credits".into(), codex_credits(credits));
    }
    if !has_windows {
        windows.insert(CREDITS_ONLY.into(), Value::Bool(true));
    }
    Some(windows)
}

fn epoch(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Option<f64> {
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    t.tm_year = year - 1900;
    t.tm_mon = month;
    t.tm_mday = day;
    t.tm_hour = hour;
    t.tm_min = minute;
    let seconds = unsafe { libc::timegm(&mut t) };
    // timegm normalizes; a changed field means the date does not exist (Feb 30).
    (t.tm_mday == day && t.tm_mon == month).then_some(seconds as f64)
}

/// The next instant matching a printed UTC `Mon D, H[:MM]am` reset, which must be
/// in the future and within one weekly window plus a day; otherwise unknown.
fn reset_time(month: &str, day: i32, hour: i32, minute: i32, half: &str, now: f64) -> Option<f64> {
    let month = MONTHS.iter().position(|m| *m == month)? as i32;
    if !(1..=12).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let hour = hour % 12 + if half == "pm" { 12 } else { 0 };
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    let seconds = now.floor() as libc::time_t;
    if unsafe { libc::gmtime_r(&seconds, &mut t) }.is_null() {
        return None;
    }
    let year = t.tm_year + 1900;
    let mut reset = epoch(year, month, day, hour, minute)?;
    if reset < now - DAY {
        reset = epoch(year + 1, month, day, hour, minute)?;
    }
    (reset > now && reset <= now + 8.0 * DAY).then_some(reset)
}

/// The cache after one trusted snapshot: every read window is replaced unless a
/// newer observation exists, and a window an earlier read wrote but this one no
/// longer reports is removed. Windows of other sources stay as they are.
///
/// A window listed under [`UNREADABLE`] keeps its older cached value (the read says
/// nothing about it), and a cached `credits` observation stays when the read
/// carries none (an omitted key observes nothing); an explicit credit state
/// replaces it like any other newer observation.
pub fn merge(cache: &Value, parsed: &Windows, now: f64) -> Value {
    merge_observed(cache, parsed, now, now).0
}

/// [`merge`] for a response that was requested at `started` and received at
/// `received` (the provider's snapshot is somewhere in between), also returning the
/// windows this read newly installed: those the read itself supplied (never a window
/// the cache merely kept) and the cache did not decline for a newer observation.
/// Credits are never among them. Only these are new observations of their windows.
///
/// An installed window is stamped `received` (the latest the snapshot can be, and
/// when this process learned it). A window is declined when the cache holds an
/// observation of it from after `started`: such an entry may be newer than the
/// snapshot (a late or overlapping response), and is never replaced by it.
pub fn merge_observed(
    cache: &Value,
    parsed: &Windows,
    started: f64,
    received: f64,
) -> (Value, Windows) {
    let now = received;
    let mut accepted = Windows::new();
    // Only a recognized window snapshot can say a cached window is gone.
    let removes = !parsed.contains_key(CREDITS_ONLY);
    let unreadable: Vec<&str> = parsed
        .get(UNREADABLE)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut windows = cache.as_object().cloned().unwrap_or_default();
    // Newer-cache precedence holds for an omission exactly as for a supplied window:
    // an entry observed after `started` may be newer than the snapshot this response
    // carries (a late or overlapping read, or a clock that stepped back), so what the
    // response does not name says nothing about it.
    windows.retain(|name, w| {
        !removes
            || parsed.contains_key(name)
            || w["source"] != "cli"
            || name == "credits"
            || unreadable.contains(&name.as_str())
            || w["observed_at"].as_f64().is_some_and(|t| t > started)
    });
    for (name, w) in parsed {
        if name == UNREADABLE || name == CREDITS_ONLY {
            continue;
        }
        if windows
            .get(name)
            .is_some_and(|old| old["observed_at"].as_f64().is_some_and(|t| t > started))
        {
            continue;
        }
        let mut item = w.clone();
        item["observed_at"] = json!(now);
        item["source"] = json!("cli");
        if name != "credits" {
            accepted.insert(name.clone(), item.clone());
        }
        windows.insert(name.clone(), item);
    }
    (Value::Object(windows), accepted)
}

pub(crate) fn write_private(path: &Path, value: &Value) -> CoreResult<()> {
    let temporary = path.with_extension("json.tmp");
    let mut file = open_private(&temporary, true, false)?;
    file.set_len(0)?;
    file.write_all(&serde_json::to_vec(value).map_err(|_| CoreError::Refused("invalid_cache"))?)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

/// Whether `id` was checked less than [`REFRESH_AFTER_SECONDS`] before `now`.
/// Read-only; a missing or unreadable record is not recent.
pub fn checked_recently(state: &Path, id: &str, now: f64) -> bool {
    read(&probe_path(state, id), true)
        .ok()
        .flatten()
        .and_then(|p| p["checked_at"].as_f64())
        .is_some_and(|at| (0.0..REFRESH_AFTER_SECONDS).contains(&(now - at)))
}
fn probe_path(state: &Path, id: &str) -> std::path::PathBuf {
    state.join(format!("cortex/quota/{id}.cli-probe.json"))
}

/// [`refresh_observed`] for a read that takes no time: the response is received at
/// `now`, the moment it was scheduled. For a caller with no clock of its own and for
/// tests; a reader that really waits for a provider must use [`refresh_observed`].
pub fn refresh(
    state: &Path,
    id: &str,
    now: f64,
    read_windows: impl FnOnce() -> Option<Windows>,
) -> CoreResult<Refresh> {
    refresh_observed(state, id, now, || now, read_windows)
}

/// Refresh one connection's cached windows from `read_windows` (the trusted
/// windows of one read, or `None` when it could not run or was not trusted),
/// unless checked recently or already running. A cache that cannot be read
/// safely is never overwritten.
///
/// `started` is when the read was scheduled: it decides whether the connection is
/// due and is what the probe record keeps (the cadence, and the backoff after a
/// failure). `received` is called once, after `read_windows` returned, and gives the
/// time the response arrived: the cache stamps accepted windows with it and the cost
/// journal records the span `started..received` in which the provider took its
/// snapshot (see the module documentation). A receipt time before `started` (a clock
/// that stepped back) is taken as `started`.
pub fn refresh_observed(
    state: &Path,
    id: &str,
    now: f64,
    received: impl FnOnce() -> f64,
    read_windows: impl FnOnce() -> Option<Windows>,
) -> CoreResult<Refresh> {
    refresh_inner(
        state,
        id,
        now,
        || now,
        received,
        |_| read_windows(),
        || false,
    )
}

/// [`refresh_observed`] for a reader that really waits on a provider, with a live
/// `clock` instead of a time fixed before the call.
///
/// `scheduled` is when the caller decided to read; everything between that and the
/// read (finding the CLI, waiting for the lock) is not part of the request. The
/// cadence is therefore judged on a fresh clock *after* the connection's lock is held,
/// so a probe a peer completed meanwhile is seen as the recent one it is and costs no
/// second read. The request span `started..received` is then taken as the request
/// begins (`read_windows` is given `started`) and when its response arrives, and the
/// probe record keeps `started`. A clock that stepped back is taken as `scheduled`.
/// A read that returns `None` while `abandoned()` is true was cut short by its caller:
/// it is [`Refresh::Abandoned`] and leaves no probe behind.
pub fn refresh_clocked(
    state: &Path,
    id: &str,
    scheduled: f64,
    clock: impl Fn() -> f64,
    abandoned: impl Fn() -> bool,
    read_windows: impl FnOnce(f64) -> Option<Windows>,
) -> CoreResult<Refresh> {
    refresh_inner(
        state,
        id,
        scheduled,
        || clock().max(scheduled),
        || clock(),
        read_windows,
        abandoned,
    )
}

fn refresh_inner(
    state: &Path,
    id: &str,
    now: f64,
    after_lock: impl FnOnce() -> f64,
    received: impl FnOnce() -> f64,
    read_windows: impl FnOnce(f64) -> Option<Windows>,
    abandoned: impl Fn() -> bool,
) -> CoreResult<Refresh> {
    if !super::matches(r"^cn_[a-f0-9]{12}$", id) || !now.is_finite() {
        return Err(CoreError::Refused("invalid_connection_id"));
    }
    let root = state.join("cortex");
    let quota = root.join("quota");
    for directory in [&root, &quota] {
        private_directory(directory, true)?;
    }
    let lock = AccessLock::acquire(
        &quota.join(format!("{id}.cli-probe.lock")),
        true,
        true,
        Duration::ZERO,
    );
    let _held = match lock {
        Ok(held) => held,
        Err(CoreError::Refused("busy")) => return Ok(Refresh::Busy),
        Err(e) => return Err(e),
    };
    // The lock is ours: judge the cadence now, not at the time the read was scheduled.
    let now = after_lock();
    if !now.is_finite() || checked_recently(state, id, now) {
        return Ok(Refresh::Fresh);
    }
    let path = quota.join(format!("{id}.json"));
    let store = |parsed: &Windows, received: f64| -> CoreResult<()> {
        let cache = read(&path, true)?.unwrap_or(json!({}));
        if !cache.is_object() {
            return Err(CoreError::Refused("invalid_cache"));
        }
        let (merged, accepted) = merge_observed(&cache, parsed, now, received);
        write_private(&path, &merged)?;
        // Only the weekly windows this read newly supplied feed the observed-cost
        // journal (best effort), with the span the provider's snapshot is in: a window
        // the cache merely kept (credit-only, unreadable, omitted) is no new
        // observation of it.
        crate::native_routes::cost::record_windows(
            state,
            id,
            &Value::Object(accepted),
            now,
            received,
        );
        Ok(())
    };
    // A refused cache counts as a failed check, so it is not retried on every read.
    let read = read_windows(now);
    if read.is_none() && abandoned() {
        return Ok(Refresh::Abandoned);
    }
    let ok = read.is_some_and(|parsed| {
        let received = received().max(now);
        store(&parsed, received).is_ok()
    });
    write_private(&probe_path(state, id), &json!({"checked_at":now,"ok":ok}))?;
    Ok(Refresh::Checked { ok })
}

/// The default limit scope of an authenticated Codex CLI read (`limitId` absent,
/// null or `codex`): the scope its windows carry when joined with rollout scopes.
pub const CLI_SCOPE: &str = "codex";

/// Codex windows: the rollout's, except where this cache holds a newer read of
/// the same account (`source: "cli"` with an observation time).
///
/// A rollout object that lists its limit scopes (`scopes`) keeps them apart: a
/// cache window replaces only the same field of the default `codex` scope, by
/// observation time (or opens that scope when the rollout never observed it), so it
/// is never joined to the windows of another scope. Credits do not follow that
/// clock: an authenticated credit state is authoritative for the default scope
/// while younger than [`CREDITS_MAX_AGE_SECONDS`] and unknown after it (renewed by
/// routing demand, see the module documentation), and the rollout supplies credits
/// only where no authenticated state is known. The flat display fields are one whole
/// scope: the one whose usable window was observed last (the rollout's own choice on
/// a tie), never a mix of two scopes. A rollout without `scopes` is one undivided
/// observation.
pub fn newest_codex(rollout: &Value, cache: &Value) -> Value {
    newest_codex_at(rollout, cache, now())
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// [`newest_codex`] judged at `now` (a window is usable until its reset).
pub fn newest_codex_at(rollout: &Value, cache: &Value, now: f64) -> Value {
    let mut flat = rollout.as_object().cloned().unwrap_or_default();
    let mut scopes = match flat.get("scopes") {
        Some(Value::Array(scopes)) => Some(scopes.clone()),
        _ => None,
    };
    for (name, w) in cache.as_object().into_iter().flatten() {
        let Some(at) = w["observed_at"].as_f64().filter(|_| w["source"] == "cli") else {
            continue;
        };
        // Credits follow their own precedence rule below, never the window clock.
        if matches!(name.as_str(), "scope" | "scopes" | "credits") {
            continue;
        }
        let newer = |old: Option<&Value>| {
            old.and_then(|r| r["observed_at"].as_f64())
                .is_none_or(|old| old < at)
        };
        match scopes.as_mut() {
            Some(scopes) => {
                let index = scopes
                    .iter()
                    .position(|s| s["scope"] == CLI_SCOPE)
                    .unwrap_or_else(|| {
                        scopes.push(json!({"scope":CLI_SCOPE}));
                        scopes.len() - 1
                    });
                if newer(scopes[index].get(name)) {
                    scopes[index][name] = w.clone();
                }
            }
            None => {
                if newer(flat.get(name)) {
                    flat.insert(name.clone(), w.clone());
                }
            }
        }
    }
    // Source precedence of the credit state of the default scope: an authenticated
    // observation is authoritative for it and a rollout line never overrides it (a
    // session also writes credit flags it merely copied from an older observation,
    // so a line's time proves nothing about when the provider reported them). The
    // rollout supplies the credit state only where no authenticated one is known.
    if let Some(credits) = authenticated_credits(cache, now) {
        match scopes.as_mut() {
            Some(scopes) => {
                let index = scopes
                    .iter()
                    .position(|s| s["scope"] == CLI_SCOPE)
                    .unwrap_or_else(|| {
                        scopes.push(json!({"scope":CLI_SCOPE}));
                        scopes.len() - 1
                    });
                scopes[index]["credits"] = credits;
            }
            None => {
                flat.insert("credits".into(), credits);
            }
        }
    }
    let Some(scopes) = scopes else {
        return Value::Object(flat);
    };
    // The flat display: the scope whose usable window was observed last.
    let id = |s: &Value| s["scope"].as_str().map(str::to_owned);
    let original = flat.get("scope").and_then(Value::as_str).map(str::to_owned);
    let newest = |s: &Value| -> Option<Option<f64>> {
        let mut newest: Option<Option<f64>> = None;
        for name in ["primary", "secondary"] {
            let w = &s[name];
            let usable = w["used"]
                .as_f64()
                .is_some_and(|n| n.is_finite() && (0.0..=100.0).contains(&n))
                && w["resets_at"].as_f64().is_none_or(|t| t > now);
            if !usable {
                continue;
            }
            let at = w["observed_at"].as_f64();
            newest = Some(match newest {
                Some(old) if later(old, at) => old,
                _ => at,
            });
        }
        newest
    };
    let mut chosen: Option<(usize, Option<f64>)> = None;
    for (index, scope) in scopes.iter().enumerate() {
        let Some(at) = newest(scope) else { continue };
        let better = match chosen {
            None => true,
            Some((best, best_at)) => {
                later(at, best_at) && !later(best_at, at)
                    || !later(at, best_at)
                        && !later(best_at, at)
                        && id(scope) == original
                        && id(&scopes[best]) != original
            }
        };
        if better {
            chosen = Some((index, at));
        }
    }
    if let Some((index, _)) = chosen {
        for key in ["primary", "secondary", "credits", "scope"] {
            flat.remove(key);
        }
        for (key, value) in scopes[index].as_object().into_iter().flatten() {
            if key != "scope" || value.is_string() {
                flat.insert(key.clone(), value.clone());
            }
        }
    }
    flat.insert("scopes".into(), Value::Array(scopes));
    Value::Object(flat)
}

/// The authenticated credit observation of a cache, as the routing policy reads
/// it: the cached flags while younger than [`CREDITS_MAX_AGE_SECONDS`], else an
/// explicit unknown (stale credit state never covers a route and does not fall
/// back to a rollout). `None` when the cache holds no authenticated observation.
fn authenticated_credits(cache: &Value, now: f64) -> Option<Value> {
    let credits = cache.get("credits").filter(|c| c["source"] == "cli")?;
    let at = credits["observed_at"].as_f64()?;
    let age = now - at;
    if (-REFRESH_AFTER_SECONDS..=CREDITS_MAX_AGE_SECONDS).contains(&age) {
        Some(credits.clone())
    } else {
        Some(json!({"unknown":true,"observed_at":at,"source":"cli","expired":true}))
    }
}

/// Whether the cache holds an authenticated credit state that would cover the plan
/// (`has_credits` and `unlimited`) and has outlived [`CREDITS_MAX_AGE_SECONDS`] at
/// `now`: it counts as unknown only because it is old, so a renewal can still
/// restore it. A state that never covered, or an omitted one, is not worth waiting for.
pub fn covering_credits_expired(cache: &Value, now: f64) -> bool {
    let credits = &cache["credits"];
    credits["source"] == "cli"
        && credits["has_credits"] == true
        && credits["unlimited"] == true
        && authenticated_credits(cache, now).is_some_and(|c| c["expired"] == true)
}

/// Whether observation time `a` is strictly later than `b`; an untimed observation
/// is the oldest possible.
fn later(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        _ => false,
    }
}

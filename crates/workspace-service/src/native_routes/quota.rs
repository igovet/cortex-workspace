//! Bounded read-only Codex rollout observations. Absence is unknown, not zero.
//! Provider credits are recorded as reported; whether they suffice is decided only
//! by the routing policy (`policy::credits_in`), never here.
//!
//! # Observation contract
//!
//! * **Scope.** A record's scope is its `limit_id`. A record without a usable
//!   string ID is *unidentified*: it is its own scope and is never assumed to
//!   belong to, or to be compatible with, any explicit ID. Observations of
//!   different scopes are never joined, in one home or across homes.
//! * **Order.** Records are ordered by their parsed timestamp, never by file
//!   modification time (which only chooses the bounded set of files read: the ten
//!   newest files of the two newest days, equal times ordered by path before the
//!   cut, so the set never depends on directory order). A timed
//!   record outranks an untimed one; equal or missing times fall back to a
//!   deterministic position (file path order, then line). Rollout time says when a
//!   line was written, not when the provider refreshed anything.
//! * **State.** Every field has its own newest observation per scope: `primary`,
//!   `secondary` and `credits`. The credit field is `absent` (key missing: nothing
//!   observed, an older signal stands), `unknown` (key present but null or
//!   malformed: an observation that displaces older credits and decides nothing) or
//!   known (`has_credits` and `unlimited` booleans, as reported).
//! * **Applicable scope (display only).** The scope of the newest record that
//!   carries a plan window; its fields are the flat `primary`/`secondary`/`credits`
//!   view. A scope with credits only is applicable only when no scope has any
//!   window. Routing never reads this selection: the `scopes` list carries every
//!   observed scope, and the policy judges each live window against the credits of
//!   its own scope, so no scope can erase or cover another scope's window.
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
fn children(path: &Path) -> Vec<PathBuf> {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
        return Vec::new();
    }
    std::fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .take(4096)
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink()))
        .map(|e| e.path())
        .collect()
}
const FIELDS: [&str; 3] = ["primary", "secondary", "credits"];
const CREDITS: usize = 2;
/// Strict time order where an untimed observation is the oldest possible.
fn compare_time(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}
/// One observation of one field: its record time, its deterministic position in
/// the bounded scan (path order, line) and the value as reported.
#[derive(Clone, Debug)]
struct Field {
    at: Option<f64>,
    order: (usize, usize),
    value: Value,
}
impl Field {
    /// Strictly newer than `other` read from the same home.
    fn newer_than(&self, other: &Field) -> bool {
        match compare_time(self.at, other.at) {
            Ordering::Equal => self.order > other.order,
            ordering => ordering == Ordering::Greater,
        }
    }
}
type Slots = [Option<Field>; 3];
/// What one home's bounded rollout set observed, per scope and field.
#[derive(Clone, Debug, Default)]
pub(super) struct Observed(BTreeMap<Option<String>, Slots>);
impl Observed {
    fn offer(&mut self, scope: Option<String>, slot: usize, field: Field) {
        let slots = self.0.entry(scope).or_default();
        if slots[slot].as_ref().is_none_or(|old| field.newer_than(old)) {
            slots[slot] = Some(field);
        }
    }
    /// The scope of this home's newest observation among `slots`, with its time.
    fn newest(&self, slots: std::ops::Range<usize>) -> Option<(&Option<String>, &Field)> {
        self.0
            .iter()
            .filter_map(|(scope, fields)| {
                fields[slots.clone()]
                    .iter()
                    .flatten()
                    .reduce(|a, b| if b.newer_than(a) { b } else { a })
                    .map(|field| (scope, field))
            })
            .reduce(|a, b| if b.1.newer_than(a.1) { b } else { a })
    }
}
/// The credit observation of one record: `None` when the record has no `credits`
/// key at all (absent), an explicit unknown marker for a null or malformed value,
/// else the flags (and balance) as reported.
fn credit_observation(limits: &Value, at: Option<f64>) -> Option<Value> {
    let credits = limits.get("credits")?;
    let mut seen = match (
        credits["has_credits"].as_bool(),
        credits["unlimited"].as_bool(),
    ) {
        (Some(has), Some(unlimited)) => {
            let mut seen = json!({"has_credits":has,"unlimited":unlimited});
            // The balance (a decimal string in the rollout) is kept as observed.
            if credits["balance"].is_string() || credits["balance"].is_number() {
                seen["balance"] = credits["balance"].clone();
            }
            seen
        }
        _ => json!({"unknown":true}),
    };
    if let Some(at) = at {
        seen["observed_at"] = json!(at);
    }
    Some(seen)
}
fn scan(home: &Path) -> Observed {
    let mut days = Vec::new();
    for year in children(&home.join("sessions")) {
        for month in children(&year) {
            days.extend(children(&month));
        }
    }
    days.sort();
    days.reverse();
    days.truncate(2);
    let mut files = Vec::new();
    for day in days {
        files.extend(
            children(&day)
                .into_iter()
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl")),
        );
    }
    // File modification time only bounds which files are read. Equal times fall
    // back to the path, so the bounded set never depends on directory order.
    let mut timed: Vec<_> = files
        .into_iter()
        .map(|p| (p.metadata().and_then(|m| m.modified()).ok(), p))
        .collect();
    timed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    timed.truncate(10);
    let mut files: Vec<PathBuf> = timed.into_iter().map(|(_, p)| p).collect();
    // Every selected file is read, then ordered by path, so a record's rank
    // never depends on file times and the result never on directory order.
    files.sort();
    let mut observed = Observed::default();
    for (rank, path) in files.into_iter().enumerate() {
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        else {
            continue;
        };
        let Ok(m) = file.metadata() else {
            continue;
        };
        if !m.is_file() {
            continue;
        }
        if file
            .seek(SeekFrom::Start(m.len().saturating_sub(256 * 1024)))
            .is_err()
        {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(256 * 1024).read_to_end(&mut bytes).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (line_number, line) in text.lines().enumerate() {
            if !line.contains("rate_limits") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let limits = &v["payload"]["rate_limits"];
            if limits.as_object().is_none_or(|m| m.is_empty()) {
                continue;
            }
            let scope = limits["limit_id"].as_str().map(str::to_owned);
            let at = v["timestamp"].as_str().and_then(timestamp);
            let order = (rank, line_number);
            for (slot, name) in FIELDS[..CREDITS].iter().enumerate() {
                let w = &limits[*name];
                if w["used_percent"].is_number() {
                    let mut seen = json!({"used":w["used_percent"],"resets_at":w["resets_at"],"window_minutes":w["window_minutes"]});
                    if let Some(at) = at {
                        seen["observed_at"] = json!(at);
                    }
                    observed.offer(
                        scope.clone(),
                        slot,
                        Field {
                            at,
                            order,
                            value: seen,
                        },
                    );
                }
            }
            if let Some(value) = credit_observation(limits, at) {
                observed.offer(scope, CREDITS, Field { at, order, value });
            }
        }
    }
    observed
}
/// One connection's rollout observations (its homes) as one object. Its flat
/// `primary`, `secondary` and `credits` (with the owning `scope`, absent when
/// unidentified) are the display view: the applicable scope's newest fields, each
/// exactly as the home that observed it last reported it. `scopes` lists every
/// observed scope the same way (`scope` is `null` when unidentified), so the
/// routing policy judges each window against the credits of its own scope only.
/// A later observation of one field never removes another field; an absent credit
/// field never replaces a credit signal, while an explicit unknown one does. No
/// headroom is invented.
fn merge(native: &Observed, private: &Observed) -> Value {
    let applicable = |slots: std::ops::Range<usize>| -> Option<Option<String>> {
        match (native.newest(slots.clone()), private.newest(slots)) {
            (Some(n), Some(p)) => Some(if compare_time(p.1.at, n.1.at) == Ordering::Greater {
                p.0.clone()
            } else {
                n.0.clone()
            }),
            (Some(one), None) | (None, Some(one)) => Some(one.0.clone()),
            (None, None) => None,
        }
    };
    let Some(scope) = applicable(0..CREDITS).or_else(|| applicable(CREDITS..CREDITS + 1)) else {
        return Value::Object(serde_json::Map::new());
    };
    fn of<'a>(home: &'a Observed, scope: &Option<String>, slot: usize) -> Option<&'a Field> {
        home.0.get(scope).and_then(|s| s[slot].as_ref())
    }
    // One scope's fields. Across homes the later record time wins; ties keep the
    // native home.
    let combined = |scope: &Option<String>| {
        let mut merged = serde_json::Map::new();
        for (slot, name) in FIELDS.iter().enumerate() {
            let pick = match (of(native, scope, slot), of(private, scope, slot)) {
                (Some(n), Some(p)) => {
                    if compare_time(p.at, n.at) == Ordering::Greater {
                        p
                    } else {
                        n
                    }
                }
                (Some(one), None) | (None, Some(one)) => one,
                (None, None) => continue,
            };
            merged.insert((*name).to_owned(), pick.value.clone());
        }
        merged
    };
    let mut flat = combined(&scope);
    if let Some(id) = &scope {
        flat.insert("scope".to_owned(), json!(id));
    }
    let mut all: Vec<&Option<String>> = native.0.keys().chain(private.0.keys()).collect();
    all.sort();
    all.dedup();
    let scopes: Vec<Value> = all
        .into_iter()
        .map(|id| {
            let mut entry = combined(id);
            entry.insert("scope".to_owned(), json!(id));
            Value::Object(entry)
        })
        .collect();
    flat.insert("scopes".to_owned(), Value::Array(scopes));
    Value::Object(flat)
}
/// One Codex home read alone.
pub(super) fn codex(home: &Path) -> Value {
    merge(&scan(home), &Observed::default())
}
/// The owner's native Codex directory and a connection's private `CODEX_HOME`
/// read as one observation.
pub(super) fn codex_homes(native: &Path, private: &Path) -> Value {
    merge(&scan(native), &scan(private))
}
/// Epoch seconds of an exact UTC `YYYY-MM-DDTHH:MM:SS[.fff]Z` rollout timestamp.
pub(crate) fn timestamp(text: &str) -> Option<f64> {
    let c = regex::Regex::new(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(\.\d{1,9})?Z$")
        .unwrap()
        .captures(text)?;
    let field = |i: usize| c[i].parse::<i32>().ok();
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    t.tm_year = field(1)? - 1900;
    t.tm_mon = field(2)? - 1;
    t.tm_mday = field(3)?;
    t.tm_hour = field(4)?;
    t.tm_min = field(5)?;
    t.tm_sec = field(6)?;
    let (month, day) = (t.tm_mon, t.tm_mday);
    if !(0..24).contains(&t.tm_hour) || !(0..60).contains(&t.tm_min) || !(0..60).contains(&t.tm_sec)
    {
        return None;
    }
    let seconds = unsafe { libc::timegm(&mut t) } as f64;
    let fraction = c
        .get(7)
        .map_or(Some(0.0), |f| f.as_str().parse::<f64>().ok())?;
    (t.tm_mon == month && t.tm_mday == day).then_some(seconds + fraction)
}
#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    fn home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("quota-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&home).ok();
        std::fs::create_dir_all(home.join("sessions/2026/12/05")).unwrap();
        home
    }
    /// One rollout file with an explicit modification time (epoch seconds).
    fn put(home: &Path, file: &str, mtime: u64, lines: &[String]) {
        let path = home.join("sessions/2026/12/05").join(file);
        std::fs::write(&path, lines.join("\n")).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime))
            .unwrap();
    }
    fn at(minute: u32) -> String {
        format!("2026-12-05T10:{minute:02}:00Z")
    }
    fn record(minute: u32, scope: Option<&str>, mut limits: Value) -> String {
        if let Some(scope) = scope {
            limits["limit_id"] = json!(scope);
        }
        json!({"timestamp":at(minute),"payload":{"rate_limits":limits}}).to_string()
    }
    fn w(used: f64) -> Value {
        json!({"used_percent":used,"resets_at":4102444800.0})
    }
    fn unlimited() -> Value {
        json!({"has_credits":true,"unlimited":true})
    }
    fn none() -> Value {
        json!({"has_credits":false,"unlimited":false,"balance":"0"})
    }
    #[test]
    fn rollout_credits_keep_flags_and_balance_and_mark_malformed_unknown() {
        let home = std::env::temp_dir().join(format!("quota-credits-{}", std::process::id()));
        let day = home.join("sessions/2026/12/05");
        std::fs::create_dir_all(&day).unwrap();
        let line = |credits: &str| {
            format!(
                "{{\"timestamp\":\"2026-12-05T10:00:00Z\",\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":100.0,\"resets_at\":1,\"window_minutes\":300}},\"credits\":{credits}}}}}}}\n"
            )
        };
        let file = day.join("r.jsonl");
        std::fs::write(
            &file,
            line(r#"{"has_credits":true,"unlimited":false,"balance":"42809.5"}"#),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["credits"]["has_credits"], true);
        assert_eq!(seen["credits"]["unlimited"], false);
        assert_eq!(seen["credits"]["balance"], "42809.5");
        assert!(seen["credits"]["observed_at"].is_number());
        // The reader records what the provider reported and decides nothing: a
        // malformed balance stays as observed, a null one is not kept, and neither
        // makes credits sufficient (the routing policy's rule, `credits_in`).
        std::fs::write(
            &file,
            line(r#"{"has_credits":true,"unlimited":false,"balance":"lots"}"#),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["credits"]["has_credits"], true);
        assert_eq!(seen["credits"]["balance"], "lots");
        std::fs::write(
            &file,
            line(r#"{"has_credits":true,"unlimited":false,"balance":null}"#),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["credits"]["has_credits"], true);
        assert!(seen["credits"]["balance"].is_null());
        // A malformed or null credit object is an explicit unknown observation
        // (with its time), not a credit signal and not the absence of one.
        for malformed in [
            r#"{"has_credits":"yes"}"#,
            "null",
            r#"{"has_credits":true}"#,
        ] {
            std::fs::write(&file, line(malformed)).unwrap();
            let seen = super::codex(&home);
            assert_eq!(seen["credits"]["unknown"], true, "{malformed}");
            assert!(seen["credits"]["has_credits"].is_null(), "{malformed}");
            assert!(seen["credits"]["observed_at"].is_number(), "{malformed}");
        }
        std::fs::remove_dir_all(&home).ok();
    }
    #[test]
    fn sparse_records_keep_each_window_and_the_credit_signal_within_one_scope() {
        let home = home("sparse");
        let file = home.join("sessions/2026/12/05/r.jsonl");
        // Older secondary 100% and credits, newer primary-only and credits-only lines.
        std::fs::write(
            &file,
            [
                record(0, None, json!({"secondary":w(100.0),"credits":unlimited()})),
                record(1, None, json!({"primary":w(40.0)})),
                record(2, None, json!({"credits":none()})),
            ]
            .join("\n"),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["secondary"]["used"], 100.0);
        assert_eq!(seen["primary"]["used"], 40.0);
        // The newest credit signal is the later "none", not the older unlimited.
        assert_eq!(seen["credits"]["unlimited"], false);
        assert_eq!(
            seen["credits"]["observed_at"],
            super::timestamp("2026-12-05T10:02:00Z").unwrap()
        );
        // A record of another limit scope is neither combined with nor borrowed from.
        std::fs::write(
            &file,
            [
                record(
                    0,
                    Some("codex"),
                    json!({"secondary":w(100.0),"credits":unlimited()}),
                ),
                record(1, Some("spark"), json!({"primary":w(40.0)})),
            ]
            .join("\n"),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["primary"]["used"], 40.0);
        assert!(seen["secondary"].is_null() && seen["credits"].is_null());
        std::fs::remove_dir_all(&home).ok();
    }
    #[test]
    fn record_time_orders_observations_whatever_the_file_times_or_names() {
        let home = home("order");
        // The file with the older records has the later modification time, and
        // the reverse: the result is the same.
        for (a_mtime, b_mtime) in [(2_000, 1_000), (1_000, 2_000)] {
            put(
                &home,
                "a.jsonl",
                a_mtime,
                &[record(
                    0,
                    Some("codex"),
                    json!({"primary":w(100.0),"secondary":w(100.0),"credits":unlimited()}),
                )],
            );
            put(
                &home,
                "b.jsonl",
                b_mtime,
                &[record(
                    1,
                    Some("codex"),
                    json!({"primary":w(40.0),"credits":none()}),
                )],
            );
            let seen = super::codex(&home);
            assert_eq!(seen["primary"]["used"], 40.0, "{a_mtime}");
            assert_eq!(seen["secondary"]["used"], 100.0, "{a_mtime}");
            assert_eq!(seen["credits"]["unlimited"], false, "{a_mtime}");
        }
        // Equal record times fall back to path order, then line order, never to
        // file times.
        for (a_mtime, b_mtime) in [(2_000, 1_000), (1_000, 2_000)] {
            put(
                &home,
                "a.jsonl",
                a_mtime,
                &[record(0, None, json!({"primary":w(10.0)}))],
            );
            put(
                &home,
                "b.jsonl",
                b_mtime,
                &[
                    record(0, None, json!({"primary":w(20.0)})),
                    record(0, None, json!({"primary":w(30.0)})),
                ],
            );
            assert_eq!(super::codex(&home)["primary"]["used"], 30.0, "{a_mtime}");
        }
        // An untimed record never outranks a timed one, whichever comes later.
        put(
            &home,
            "a.jsonl",
            1_000,
            &[record(0, None, json!({"primary":w(10.0)}))],
        );
        put(
            &home,
            "b.jsonl",
            2_000,
            &[json!({"payload":{"rate_limits":{"primary":w(90.0)}}}).to_string()],
        );
        assert_eq!(super::codex(&home)["primary"]["used"], 10.0);
        std::fs::remove_dir_all(&home).ok();
    }
    #[test]
    fn credit_state_is_absent_unknown_or_known_and_only_the_newest_non_absent_counts() {
        let home = home("state");
        let file = home.join("sessions/2026/12/05/r.jsonl");
        let credits = |lines: Vec<String>| {
            std::fs::write(&file, lines.join("\n")).unwrap();
            super::codex(&home)["credits"].clone()
        };
        // Absent: later records without a credit key leave the older signal.
        let seen = credits(vec![
            record(0, None, json!({"primary":w(100.0),"credits":unlimited()})),
            record(1, None, json!({"primary":w(100.0)})),
        ]);
        assert_eq!(seen["unlimited"], true);
        // Unknown displaces the older known signal and is itself displaced by a
        // newer known one.
        let seen = credits(vec![
            record(0, None, json!({"primary":w(100.0),"credits":unlimited()})),
            record(1, None, json!({"credits":null})),
        ]);
        assert_eq!(seen["unknown"], true);
        let seen = credits(vec![
            record(0, None, json!({"primary":w(100.0),"credits":unlimited()})),
            record(1, None, json!({"credits":null})),
            record(2, None, json!({"credits":none()})),
        ]);
        assert_eq!(seen["unlimited"], false);
        std::fs::remove_dir_all(&home).ok();
    }
    #[test]
    fn a_newest_scope_without_windows_is_not_applicable_while_another_scope_has_windows() {
        let home = home("scope");
        let file = home.join("sessions/2026/12/05/r.jsonl");
        std::fs::write(
            &file,
            [
                record(0, Some("codex"), json!({"primary":w(100.0)})),
                record(1, Some("other"), json!({"credits":unlimited()})),
            ]
            .join("\n"),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert_eq!(seen["primary"]["used"], 100.0);
        assert!(
            seen["credits"].is_null(),
            "another scope's credits are not borrowed"
        );
        // With no window anywhere the newest scope's credits are all there is.
        std::fs::write(
            &file,
            record(1, Some("other"), json!({"credits":unlimited()})),
        )
        .unwrap();
        let seen = super::codex(&home);
        assert!(seen["primary"].is_null() && seen["credits"]["unlimited"] == true);
        // An unidentified record is its own scope, not any explicit one.
        std::fs::write(
            &file,
            [
                record(0, Some("codex"), json!({"primary":w(100.0)})),
                record(1, None, json!({"credits":unlimited()})),
            ]
            .join("\n"),
        )
        .unwrap();
        assert!(super::codex(&home)["credits"].is_null());
        std::fs::remove_dir_all(&home).ok();
    }
    #[test]
    fn homes_join_only_one_scope_and_ties_keep_the_native_home_in_either_orientation() {
        let native = home("native");
        let private = home("private");
        let both = |n: &[String], p: &[String]| {
            put(&native, "r.jsonl", 1_000, n);
            put(&private, "r.jsonl", 1_000, p);
            super::codex_homes(&native, &private)
        };
        // Same scope: each field from the home that observed it last.
        let seen = both(
            &[record(
                0,
                Some("codex"),
                json!({"secondary":w(100.0),"credits":none()}),
            )],
            &[record(
                1,
                Some("codex"),
                json!({"primary":w(40.0),"credits":unlimited()}),
            )],
        );
        assert_eq!(seen["secondary"]["used"], 100.0);
        assert_eq!(seen["primary"]["used"], 40.0);
        assert_eq!(seen["credits"]["unlimited"], true);
        // Differing explicit scopes are not joined: the window scope's evidence
        // stands alone, in both orientations and whichever record is newer.
        for credit_scope in [Some("other"), None] {
            for credits_minute in [0, 2] {
                let plan = [record(1, Some("codex"), json!({"primary":w(100.0)}))];
                let credits = [record(
                    credits_minute,
                    credit_scope,
                    json!({"credits":unlimited()}),
                )];
                let seen = both(&plan, &credits);
                assert!(seen["credits"].is_null(), "{credits_minute}");
                assert_eq!(seen["primary"]["used"], 100.0);
                let seen = both(&credits, &plan);
                assert!(seen["credits"].is_null(), "{credits_minute}");
                assert_eq!(seen["primary"]["used"], 100.0);
            }
        }
        // Equal times: the native home wins, whatever else differs.
        let seen = both(
            &[record(1, None, json!({"primary":w(10.0)}))],
            &[record(1, None, json!({"primary":w(90.0)}))],
        );
        assert_eq!(seen["primary"]["used"], 10.0);
        // An untimed observation never beats a timed one across homes.
        let untimed = json!({"payload":{"rate_limits":{"primary":w(90.0)}}}).to_string();
        let seen = both(
            &[untimed.clone()],
            &[record(0, None, json!({"primary":w(10.0)}))],
        );
        assert_eq!(seen["primary"]["used"], 10.0);
        let seen = both(&[record(0, None, json!({"primary":w(10.0)}))], &[untimed]);
        assert_eq!(seen["primary"]["used"], 10.0);
        std::fs::remove_dir_all(&native).ok();
        std::fs::remove_dir_all(&private).ok();
    }
    #[test]
    fn rollout_timestamps_are_exact_utc_or_unknown() {
        assert_eq!(
            super::timestamp("2026-11-16T22:54:43.056Z"),
            Some(1_794_869_683.056)
        );
        assert_eq!(
            super::timestamp("2026-11-16T22:54:43Z"),
            Some(1_794_869_683.0)
        );
        for bad in [
            "2026-11-16 22:54:43Z",
            "2026-02-30T00:00:00Z",
            "2026-11-16T24:00:00Z",
            "2026-11-16T22:54:43+02:00",
            "",
        ] {
            assert_eq!(super::timestamp(bad), None, "{bad}");
        }
    }
}

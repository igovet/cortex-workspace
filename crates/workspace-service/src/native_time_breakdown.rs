//! Where a task's wall-clock time went, projected from its recorded runtime events only.
//!
//! The runtime owns this projection: the model proposes nothing and the owner's clock
//! is never consulted. Every moment between the task's creation and now is counted
//! once, under the first rule that holds for it (highest priority first):
//!
//! 1. the task is in a final state (completed, cancelled, failed): not counted at all,
//!    so the gap before a reopen is never shown as slowness;
//! 2. the task is paused: by the owner, by the service (a stop, an upgrade or an
//!    automatic runtime pause, from the recorded `initiator`), or with no recorded cause;
//! 3. the owner is being waited for (an open question or permission decision, or the
//!    waiting-for-owner states);
//! 4. waiting for capacity (engine slots, provider routes, memory, heavy-command slots);
//! 5. waiting for a file another task holds (a write conflict);
//! 6. a coordinator, reviewer or worker session runs (a worker attempt that a later
//!    attempt of the same node replaced is `redo`, ranked below live work);
//! 7. a runtime verification command runs, or the task is in its verifying state;
//! 8. otherwise nobody acts: idle.
//!
//! Concurrent actors are counted once, so the total equals the elapsed live time. Waits
//! outrank running because a worker blocked on a permission is not working. A wait that
//! no event closed ends at the next recorded stop, pause or recovery. Counts come from
//! the same events. A task with more than [`LIMIT`] relevant events is marked truncated.
//! The result is cached per store, task and last event; a hit only extends the open category.
use super::progress::{Event, AT_MS};
use cortex_core::{store::database_path, CoreResult};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const LIMIT: usize = 20_000;
const CACHE_ENTRIES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cat {
    PausedOwner,
    PausedService,
    PausedUnattributed,
    OwnerWait,
    Capacity,
    FileConflict,
    Coordinator,
    Reviewer,
    Worker,
    Redo,
    Verification,
    Idle,
}
const ALL: [Cat; 12] = [
    Cat::Coordinator,
    Cat::Worker,
    Cat::Reviewer,
    Cat::Verification,
    Cat::OwnerWait,
    Cat::PausedOwner,
    Cat::PausedService,
    Cat::PausedUnattributed,
    Cat::Capacity,
    Cat::FileConflict,
    Cat::Redo,
    Cat::Idle,
];
/// First match wins in the sweep (pauses are decided by the task state before this).
const PRIORITY: [Cat; 9] = [
    Cat::OwnerWait,
    Cat::Capacity,
    Cat::FileConflict,
    Cat::Coordinator,
    Cat::Reviewer,
    Cat::Worker,
    Cat::Redo,
    Cat::Verification,
    Cat::Idle,
];
impl Cat {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::PausedOwner => "paused_owner",
            Self::PausedService => "paused_service",
            Self::PausedUnattributed => "paused_unattributed",
            Self::OwnerWait => "owner_wait",
            Self::Capacity => "capacity",
            Self::FileConflict => "file_conflict",
            Self::Coordinator => "coordinator",
            Self::Reviewer => "reviewer",
            Self::Worker => "worker",
            Self::Redo => "redo",
            Self::Verification => "verification",
            Self::Idle => "idle",
        }
    }
    fn ix(self) -> usize {
        self as usize
    }
}

const KINDS: &[&str] = &[
    "TASK_STATE_CHANGED",
    "OWNER_TASK_PAUSED",
    "AUTOMATIC_PAUSED",
    "USER_QUESTION_REQUESTED",
    "RUNTIME_DELIVERY_INPUT_REQUESTED",
    "USER_ANSWER_RECEIVED",
    "NATIVE_PERMISSION_DECISION_OPENED",
    "NATIVE_PERMISSION_DECISION_ANSWERED",
    "NATIVE_PERMISSION_DECISION_WITHDRAWN",
    "NATIVE_WORKER_CAPACITY_WAITING",
    "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
    "NATIVE_PROVIDER_ROUTE_WAITING",
    "NATIVE_PROVIDER_ROUTE_WAIT_ENDED",
    "NATIVE_RESOURCE_WAITING",
    "NATIVE_RESOURCE_WAIT_ENDED",
    "NATIVE_WRITE_CONFLICT_WAITING",
    "NATIVE_WRITE_CONFLICT_WAIT_ENDED",
    "PLAN_ACCEPTED",
    "USER_STEERING",
    "ASSIGNMENT_CREATED",
    "NATIVE_ATTEMPT_DELIVERY",
    "WORKER_COMPLETED",
    "WORKER_FAILED",
    "WORKER_RELEASED",
    "ATTEMPT_ENDED",
    "NATIVE_TURN_SETTLED",
    "NATIVE_SESSION_CONFIGURED",
    "NATIVE_SESSION_PATH",
    "NATIVE_DRIVER_STOPPED",
    "NATIVE_RECOVERY_REQUIRED",
    "NATIVE_RECOVERY_RESUMED",
    "REVIEW_STARTED",
    "ASSIGNMENT_RETRIED",
    "WORKER_RESULT_REFUSED",
    "VERIFICATION_FAILED",
    "CHECK_EXECUTION_STARTED",
    "CHECK_EXECUTION_FINISHED",
];

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Counts {
    pub assignments: u64,
    pub review_starts: u64,
    pub retries: u64,
    pub refusals: u64,
    pub verification_failures: u64,
    /// Execution attempts that continued a saved engine session, and those that started a
    /// new one with the reason (`NATIVE_SESSION_PATH`).
    pub sessions_resumed: u64,
    pub sessions_fresh: u64,
    pub fresh_reasons: BTreeMap<String, u64>,
    /// Fresh sessions seeded with a compact handoff instead of the full capsule.
    pub sessions_handoff: u64,
    /// The capsule part of each worker attempt's first prompt, by its kind (`full`,
    /// `compact_handoff`, `reference`): how many and how many bytes.
    pub first_capsules: BTreeMap<String, (u64, u64)>,
    /// Capacity waits of the runtime's own resource admission by recorded reason
    /// (`heavy_command_slot`, `memory_headroom`, ...): how many waits and how long, so the
    /// owner sees how much time went to heavy-command slots as opposed to memory.
    pub capacity_reasons: BTreeMap<String, (u64, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Breakdown {
    pub ms: [i64; 12],
    pub n: [u64; 12],
    /// The category the task is in right now; a later read adds the time since `observed_at` to it.
    pub open: Option<Cat>,
    pub observed_at: i64,
    pub truncated: bool,
    pub counts: Counts,
}
impl Breakdown {
    pub(crate) fn wall_ms(&self) -> i64 {
        self.ms.iter().sum()
    }
    #[cfg(test)]
    pub(crate) fn ms_of(&self, c: Cat) -> i64 {
        self.ms[c.ix()]
    }
    pub(crate) fn json(&self) -> Value {
        let categories: Vec<Value> = ALL
            .iter()
            .filter(|c| self.ms[c.ix()] > 0 || self.n[c.ix()] > 0)
            .map(|c| json!({"key":c.key(),"ms":self.ms[c.ix()],"count":self.n[c.ix()]}))
            .collect();
        json!({
            "wallMs": self.wall_ms(),
            "observedAt": self.observed_at,
            "openCategory": self.open.map(Cat::key),
            "truncated": self.truncated,
            "categories": categories,
            "counts": {
                "assignments": self.counts.assignments,
                "reviewStarts": self.counts.review_starts,
                "retries": self.counts.retries,
                "refusals": self.counts.refusals,
                "verificationFailures": self.counts.verification_failures,
                "sessionsResumed": self.counts.sessions_resumed,
                "sessionsFresh": self.counts.sessions_fresh,
                "freshReasons": self.counts.fresh_reasons,
                "sessionsHandoff": self.counts.sessions_handoff,
                "firstCapsules": self.counts.first_capsules.iter()
                    .map(|(kind, (count, bytes))| (kind.clone(), json!({"count":count,"bytes":bytes})))
                    .collect::<serde_json::Map<String, Value>>(),
                "capacityReasons": self.counts.capacity_reasons.iter()
                    .map(|(reason, (count, ms))| (reason.clone(), json!({"count":count,"ms":ms})))
                    .collect::<serde_json::Map<String, Value>>(),
            },
        })
    }
    fn extended(&self, now: i64) -> Self {
        let mut next = self.clone();
        if let (Some(open), true) = (next.open, now > next.observed_at) {
            next.ms[open.ix()] += now - next.observed_at;
            next.observed_at = now;
        }
        next
    }
}

type Intervals = Vec<(i64, i64)>;
fn union(mut v: Intervals) -> Intervals {
    v.sort_unstable();
    let mut out: Intervals = Vec::new();
    for (a, b) in v {
        if b <= a {
            continue;
        }
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}
fn is_final(state: &str) -> bool {
    matches!(state, "COMPLETED" | "CANCELLED" | "FAILED")
}
fn text<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p[key].as_str()
}

#[derive(Default)]
struct Attempt {
    start: i64,
    end: Option<i64>,
    worker: bool,
    review: bool,
    assignment: Option<String>,
    /// A coordinator runs from a delivery to the settlement of its channel's turn.
    run_open: bool,
}

/// The projection from the task's events in recorded order. Pure; the tests feed it.
pub(crate) fn compute(created: i64, events: &[Event], now: i64, truncated: bool) -> Breakdown {
    let now = now.max(created);
    let mut n = [0u64; 12];
    let mut counts = Counts::default();
    let mut by_cat: Vec<Intervals> = vec![Vec::new(); 12];

    // Task state timeline, with the pause category each PAUSED stretch belongs to.
    let mut states: Vec<(i64, String, Option<Cat>)> = vec![(created, "PLANNING".into(), None)];
    let mut cause: Option<Cat> = None;
    // Moments where an unclosed wait or attempt stops being live.
    let mut breaks: Vec<i64> = Vec::new();
    // Open waits by kind and id.
    let mut waits: HashMap<(&'static str, String), i64> = HashMap::new();
    // The recorded reason of each open resource wait, and the closed spans by reason.
    let mut res_reason: HashMap<String, String> = HashMap::new();
    let mut res_spans: BTreeMap<String, Intervals> = BTreeMap::new();
    let mut owner_open: HashMap<String, i64> = HashMap::new();
    let mut conflict: Option<i64> = None;
    let mut checks: Vec<i64> = Vec::new();
    let mut attempts: BTreeMap<String, Attempt> = BTreeMap::new();
    let mut by_channel: HashMap<String, String> = HashMap::new();
    let mut node_of: HashMap<String, String> = HashMap::new();

    macro_rules! close_waits {
        ($at:expr) => {{
            for ((kind, key), start) in waits.drain() {
                by_cat[Cat::Capacity.ix()].push((start, $at));
                if kind == "res" {
                    let reason = res_reason.remove(&key).unwrap_or_else(|| "unknown".into());
                    res_spans.entry(reason).or_default().push((start, $at));
                }
            }
            if let Some(start) = conflict.take() {
                by_cat[Cat::FileConflict.ix()].push((start, $at));
            }
        }};
    }
    for e in events {
        let p = &e.payload;
        let id = |keys: &[&str]| -> String {
            keys.iter()
                .find_map(|k| text(p, k))
                .unwrap_or_default()
                .to_owned()
        };
        match e.kind.as_str() {
            "TASK_STATE_CHANGED" => {
                let state = text(p, "state").unwrap_or("").to_owned();
                if state == "PAUSED" || is_final(&state) {
                    close_waits!(e.at);
                    breaks.push(e.at);
                }
                if state == "RECOVERING" {
                    breaks.push(e.at);
                }
                let pause =
                    (state == "PAUSED").then(|| cause.take().unwrap_or(Cat::PausedUnattributed));
                if let Some(c) = pause {
                    n[c.ix()] += 1;
                }
                cause = None;
                states.push((e.at, state, pause));
            }
            "OWNER_TASK_PAUSED" => {
                cause = Some(match text(p, "initiator") {
                    Some("owner") => Cat::PausedOwner,
                    Some("service_stop" | "runtime") => Cat::PausedService,
                    _ => Cat::PausedUnattributed,
                });
            }
            "AUTOMATIC_PAUSED" => cause = Some(Cat::PausedService),
            "USER_QUESTION_REQUESTED"
            | "RUNTIME_DELIVERY_INPUT_REQUESTED"
            | "NATIVE_PERMISSION_DECISION_OPENED" => {
                let key = id(&["question_id"]);
                if !owner_open.contains_key(&key) {
                    owner_open.insert(key, e.at);
                    n[Cat::OwnerWait.ix()] += 1;
                }
            }
            "USER_ANSWER_RECEIVED"
            | "NATIVE_PERMISSION_DECISION_ANSWERED"
            | "NATIVE_PERMISSION_DECISION_WITHDRAWN" => {
                if let Some(start) = owner_open.remove(&id(&["question_id"])) {
                    by_cat[Cat::OwnerWait.ix()].push((start, e.at));
                }
                if e.kind == "USER_ANSWER_RECEIVED" {
                    if let Some(start) = conflict.take() {
                        by_cat[Cat::FileConflict.ix()].push((start, e.at));
                    }
                }
            }
            "NATIVE_WORKER_CAPACITY_WAITING"
            | "NATIVE_PROVIDER_ROUTE_WAITING"
            | "NATIVE_RESOURCE_WAITING" => {
                let (kind, key) = match e.kind.as_str() {
                    "NATIVE_WORKER_CAPACITY_WAITING" => ("cap", id(&["assignment_ref"])),
                    "NATIVE_PROVIDER_ROUTE_WAITING" => ("route", id(&["wait_id"])),
                    _ => ("res", id(&["wait_id"])),
                };
                if kind == "res" {
                    res_reason
                        .entry(key.clone())
                        .or_insert_with(|| text(p, "reason").unwrap_or("unknown").to_owned());
                }
                if waits.insert((kind, key), e.at).is_none() {
                    n[Cat::Capacity.ix()] += 1;
                } else {
                    // A repeated record of an open wait keeps its first start.
                }
            }
            "NATIVE_WORKER_CAPACITY_WAIT_ENDED"
            | "NATIVE_PROVIDER_ROUTE_WAIT_ENDED"
            | "NATIVE_RESOURCE_WAIT_ENDED" => {
                let (kind, key) = match e.kind.as_str() {
                    "NATIVE_WORKER_CAPACITY_WAIT_ENDED" => ("cap", id(&["assignment_ref"])),
                    "NATIVE_PROVIDER_ROUTE_WAIT_ENDED" => ("route", id(&["wait_id"])),
                    _ => ("res", id(&["wait_id"])),
                };
                if let Some(start) = waits.remove(&(kind, key.clone())) {
                    by_cat[Cat::Capacity.ix()].push((start, e.at));
                    if kind == "res" {
                        let reason = res_reason.remove(&key).unwrap_or_else(|| "unknown".into());
                        res_spans.entry(reason).or_default().push((start, e.at));
                    }
                }
            }
            "NATIVE_WRITE_CONFLICT_WAITING" => {
                if conflict.is_none() {
                    conflict = Some(e.at);
                    n[Cat::FileConflict.ix()] += 1;
                }
            }
            "NATIVE_WRITE_CONFLICT_WAIT_ENDED" | "PLAN_ACCEPTED" | "USER_STEERING" => {
                if let Some(start) = conflict.take() {
                    by_cat[Cat::FileConflict.ix()].push((start, e.at));
                }
            }
            "ASSIGNMENT_CREATED" => {
                counts.assignments += 1;
                if let (Some(a), Some(node)) = (text(p, "assignment_ref"), text(p, "node")) {
                    node_of.insert(a.to_owned(), node.to_owned());
                }
                if let Some(start) = conflict.take() {
                    by_cat[Cat::FileConflict.ix()].push((start, e.at));
                }
            }
            "NATIVE_SESSION_CONFIGURED" => {
                // `engine_session_ref` is `native:<attempt>:<session>`.
                let attempt = text(p, "engine_session_ref")
                    .and_then(|r| r.strip_prefix("native:"))
                    .and_then(|r| r.split(':').next());
                if let (Some(channel), Some(attempt)) = (text(p, "channel_id"), attempt) {
                    by_channel.insert(channel.to_owned(), attempt.to_owned());
                }
            }
            "NATIVE_ATTEMPT_DELIVERY" => {
                let attempt = id(&["attempt", "attempt_id"]);
                if attempt.is_empty() {
                    continue;
                }
                let worker = text(p, "role") == Some("worker");
                let review = worker && text(p, "stage") == Some("review");
                if worker && p["first"] == true {
                    if let Some(bytes) = p["capsule"]["bytes"].as_u64() {
                        let kind = p["capsule"]["kind"].as_str().unwrap_or("unrecorded");
                        let entry = counts.first_capsules.entry(kind.to_owned()).or_default();
                        entry.0 += 1;
                        entry.1 += bytes;
                    }
                }
                let entry = attempts.entry(attempt).or_insert_with(|| Attempt {
                    start: e.at,
                    worker,
                    review,
                    assignment: text(p, "assignment_ref").map(str::to_owned),
                    ..Default::default()
                });
                if !worker && !entry.run_open {
                    entry.run_open = true;
                    entry.start = e.at;
                    entry.end = None;
                }
            }
            "WORKER_COMPLETED" | "WORKER_FAILED" | "WORKER_RELEASED" | "ATTEMPT_ENDED" => {
                let attempt = id(&["attempt_id", "attempt"]);
                if let Some(a) = attempts.get_mut(&attempt) {
                    a.end = Some(a.end.map_or(e.at, |old| old.max(e.at)));
                    a.run_open = false;
                }
            }
            "NATIVE_TURN_SETTLED" => {
                if let Some(a) = text(p, "channel_id")
                    .and_then(|c| by_channel.get(c))
                    .and_then(|a| attempts.get_mut(a))
                {
                    a.end = Some(a.end.map_or(e.at, |old| old.max(e.at)));
                    a.run_open = false;
                }
            }
            "NATIVE_DRIVER_STOPPED" | "NATIVE_RECOVERY_REQUIRED" | "NATIVE_RECOVERY_RESUMED" => {
                close_waits!(e.at);
                breaks.push(e.at);
            }
            "REVIEW_STARTED" => counts.review_starts += 1,
            "ASSIGNMENT_RETRIED" => counts.retries += 1,
            "WORKER_RESULT_REFUSED" => counts.refusals += 1,
            "VERIFICATION_FAILED" => counts.verification_failures += 1,
            "NATIVE_SESSION_PATH" => {
                if text(p, "path") == Some("resumed") {
                    counts.sessions_resumed += 1;
                } else if text(p, "path") == Some("fresh") {
                    counts.sessions_fresh += 1;
                    if p["seed"].is_string() {
                        counts.sessions_handoff += 1;
                    }
                    let reason = text(p, "reason").unwrap_or("unknown");
                    *counts.fresh_reasons.entry(reason.to_owned()).or_default() += 1;
                }
            }
            "CHECK_EXECUTION_STARTED" => checks.push(e.at),
            "CHECK_EXECUTION_FINISHED" => {
                if !checks.is_empty() {
                    let start = checks.remove(0);
                    by_cat[Cat::Verification.ix()].push((start, e.at));
                    n[Cat::Verification.ix()] += 1;
                }
            }
            _ => {}
        }
        if e.kind == "OWNER_TASK_PAUSED" {
            close_waits!(e.at);
            breaks.push(e.at);
        }
    }
    // Whatever no event closed ends at `now` (the task is still waiting) unless a state clip applies below.
    for (_, start) in owner_open.drain() {
        by_cat[Cat::OwnerWait.ix()].push((start, now));
    }
    for ((kind, key), start) in waits.drain() {
        by_cat[Cat::Capacity.ix()].push((start, now));
        if kind == "res" {
            let reason = res_reason.remove(&key).unwrap_or_else(|| "unknown".into());
            res_spans.entry(reason).or_default().push((start, now));
        }
    }
    for (reason, spans) in res_spans {
        let spans = union(spans);
        counts.capacity_reasons.insert(
            reason,
            (spans.len() as u64, spans.iter().map(|(a, b)| b - a).sum()),
        );
    }
    if let Some(start) = conflict.take() {
        by_cat[Cat::FileConflict.ix()].push((start, now));
    }
    for start in checks {
        by_cat[Cat::Verification.ix()].push((start, now));
        n[Cat::Verification.ix()] += 1;
    }
    breaks.sort_unstable();

    // Attempts. An unended attempt stops at the next recorded break, else it runs on.
    let mut per_node: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
    let mut spans: Vec<(i64, i64, Cat, Option<String>)> = Vec::new();
    for (_, a) in &attempts {
        let end = a
            .end
            .filter(|end| *end >= a.start)
            .unwrap_or_else(|| breaks.iter().copied().find(|b| *b > a.start).unwrap_or(now));
        let cat = if !a.worker {
            Cat::Coordinator
        } else if a.review {
            Cat::Reviewer
        } else {
            Cat::Worker
        };
        spans.push((a.start, end, cat, a.assignment.clone()));
    }
    for (start, end, cat, assignment) in &spans {
        if *cat == Cat::Worker {
            let key = assignment
                .as_ref()
                .map(|a| node_of.get(a).cloned().unwrap_or_else(|| a.clone()))
                .unwrap_or_default();
            per_node.entry(key).or_default().push((*start, *end));
        }
    }
    // Every worker attempt of a node except its last one was started over.
    let mut redone: Vec<(i64, i64)> = Vec::new();
    for (_, list) in per_node.iter_mut() {
        list.sort_unstable();
        redone.extend(list.iter().take(list.len().saturating_sub(1)).copied());
    }
    for (start, end, cat, _) in &spans {
        let is_redo = *cat == Cat::Worker && redone.contains(&(*start, *end));
        let cat = if is_redo { Cat::Redo } else { *cat };
        by_cat[cat.ix()].push((*start, *end));
        n[cat.ix()] += 1;
    }

    let sets: Vec<Intervals> = by_cat.into_iter().map(union).collect();

    // Sweep the elapsed time between every boundary.
    let mut points: Vec<i64> = vec![created, now];
    for set in &sets {
        for (a, b) in set {
            points.extend([(*a).clamp(created, now), (*b).clamp(created, now)]);
        }
    }
    for (at, _, _) in &states {
        points.push((*at).clamp(created, now));
    }
    points.sort_unstable();
    points.dedup();
    let mut ms = [0i64; 12];
    let mut open = None;
    let mut cursors = [0usize; 12];
    let mut state_ix = 0usize;
    for w in points.windows(2) {
        let (x, y) = (w[0], w[1]);
        let mid = x + (y - x) / 2;
        while state_ix + 1 < states.len() && states[state_ix + 1].0 <= mid {
            state_ix += 1;
        }
        let (_, state, pause) = &states[state_ix];
        let label = if is_final(state) {
            None
        } else if state == "PAUSED" {
            Some(pause.unwrap_or(Cat::PausedUnattributed))
        } else if matches!(state.as_str(), "WAITING_USER" | "ANSWER_READY") {
            Some(Cat::OwnerWait)
        } else {
            let covered = |c: Cat, cursors: &mut [usize; 12]| {
                let set = &sets[c.ix()];
                let cur = &mut cursors[c.ix()];
                while *cur < set.len() && set[*cur].1 <= mid {
                    *cur += 1;
                }
                *cur < set.len() && set[*cur].0 <= mid
            };
            PRIORITY.iter().copied().find(|c| match c {
                Cat::Idle => true,
                Cat::Verification => covered(*c, &mut cursors) || state == "VERIFYING",
                c => covered(*c, &mut cursors),
            })
        };
        if let Some(label) = label {
            ms[label.ix()] += y - x;
        }
        if y == now {
            open = label;
        }
    }
    Breakdown {
        ms,
        n,
        open,
        observed_at: now,
        truncated,
        counts,
    }
}

type CacheKey = (PathBuf, String);
fn cache() -> &'static Mutex<HashMap<CacheKey, (i64, Breakdown)>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, (i64, Breakdown)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// One task's time breakdown at `now`, read from its store. Cached by the task's newest event.
pub(crate) fn read(db: &Connection, task: &str, now: i64) -> CoreResult<Breakdown> {
    let last: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let key = database_path(db).map(|p| (p, task.to_owned()));
    if let (Some(key), Ok(cached)) = (&key, cache().lock()) {
        if let Some((_, b)) = cached.get(key).filter(|(at, _)| *at == last) {
            return Ok(b.extended(now));
        }
    }
    let created: i64 = db
        .query_row(
            &format!("SELECT {AT_MS} FROM runtime_tasks WHERE task_id=?"),
            [task],
            |r| r.get::<_, Option<i64>>(0),
        )
        .unwrap_or(None)
        .unwrap_or(now);
    let kinds = KINDS
        .iter()
        .map(|k| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(",");
    let mut statement = db.prepare(&format!(
        "SELECT type,payload_json,{AT_MS} FROM runtime_events WHERE task_id=? AND type IN ({kinds}) ORDER BY id LIMIT {}",
        LIMIT + 1
    ))?;
    let mut events = statement
        .query_map([task], |r| {
            Ok(Event {
                kind: r.get(0)?,
                payload: serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null),
                at: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let truncated = events.len() > LIMIT;
    events.truncate(LIMIT);
    let computed = compute(created, &events, now, truncated);
    if let (Some(key), Ok(mut cached)) = (key, cache().lock()) {
        if cached.len() >= CACHE_ENTRIES {
            cached.clear();
        }
        cached.insert(key, (last, computed.clone()));
    }
    Ok(computed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1000;
    const M: i64 = 60 * S;
    fn ev(at: i64, kind: &str, payload: Value) -> Event {
        Event {
            kind: kind.into(),
            payload,
            at,
        }
    }
    fn state(at: i64, from: &str, to: &str) -> Event {
        ev(
            at,
            "TASK_STATE_CHANGED",
            json!({"previous":from,"state":to}),
        )
    }

    /// One task: planning, a worker later redone, a review, an owner question, an owner pause,
    /// a service-stop pause, a capacity wait, a file conflict, verification, then completion.
    fn fixture() -> Vec<Event> {
        vec![
            // 0-2 min: coordinator plans.
            ev(
                0,
                "NATIVE_SESSION_CONFIGURED",
                json!({"channel_id":"c-co","engine_session_ref":"native:co1:s"}),
            ),
            ev(
                0,
                "NATIVE_ATTEMPT_DELIVERY",
                json!({"attempt":"co1","role":"coordinator","first":true}),
            ),
            ev(2 * M, "NATIVE_TURN_SETTLED", json!({"channel_id":"c-co"})),
            ev(2 * M, "PLAN_ACCEPTED", json!({"revision":1})),
            state(2 * M, "PLANNING", "EXECUTING"),
            ev(
                2 * M,
                "ASSIGNMENT_CREATED",
                json!({"assignment_ref":"a1","node":"n1","revision":1}),
            ),
            // 2-4 min: first worker attempt fails (redo); 4-5 idle; 5-9 retry works.
            ev(
                2 * M,
                "NATIVE_ATTEMPT_DELIVERY",
                json!({"attempt":"w1","role":"worker","assignment_ref":"a1","stage":"execution","first":true,"capsule":{"bytes":5000,"kind":"compact_handoff"}}),
            ),
            ev(
                4 * M,
                "WORKER_FAILED",
                json!({"attempt_id":"w1","assignment_ref":"a1"}),
            ),
            ev(4 * M, "ASSIGNMENT_RETRIED", json!({"assignment_ref":"a1"})),
            ev(
                5 * M,
                "NATIVE_ATTEMPT_DELIVERY",
                json!({"attempt":"w2","role":"worker","assignment_ref":"a1","stage":"execution","first":true}),
            ),
            ev(
                2 * M,
                "NATIVE_SESSION_PATH",
                json!({"assignment":"a1","path":"fresh","reason":"no_candidate"}),
            ),
            ev(
                5 * M,
                "NATIVE_SESSION_PATH",
                json!({"assignment":"a1","path":"resumed","reason":"resumed","kind":"retry_checkpoint"}),
            ),
            ev(
                5 * M,
                "NATIVE_SESSION_PATH",
                json!({"assignment":"a2","path":"fresh","reason":"no_candidate"}),
            ),
            ev(
                5 * M,
                "NATIVE_SESSION_PATH",
                json!({"assignment":"a3","path":"fresh","reason":"context_too_large","seed":"compact_handoff","handoff_from":"a1"}),
            ),
            // 6-7 min the retry waits for an engine slot (outranks running).
            ev(
                6 * M,
                "NATIVE_WORKER_CAPACITY_WAITING",
                json!({"assignment_ref":"a1"}),
            ),
            ev(
                7 * M,
                "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
                json!({"assignment_ref":"a1"}),
            ),
            ev(
                9 * M,
                "WORKER_COMPLETED",
                json!({"attempt_id":"w2","assignment_ref":"a1"}),
            ),
            // 9-11 review, with an owner permission question 10-10.5.
            state(9 * M, "EXECUTING", "REVIEWING"),
            ev(9 * M, "REVIEW_STARTED", json!({"assignment_ref":"r1"})),
            ev(
                9 * M,
                "NATIVE_ATTEMPT_DELIVERY",
                json!({"attempt":"rv1","role":"worker","assignment_ref":"r1","stage":"review","first":true}),
            ),
            ev(
                10 * M,
                "NATIVE_PERMISSION_DECISION_OPENED",
                json!({"question_id":"np1"}),
            ),
            ev(
                10 * M + 30 * S,
                "NATIVE_PERMISSION_DECISION_ANSWERED",
                json!({"question_id":"np1"}),
            ),
            ev(
                11 * M,
                "WORKER_COMPLETED",
                json!({"attempt_id":"rv1","assignment_ref":"r1"}),
            ),
            // 11-12 a file conflict, 12-14 owner pause, 14-15 idle executing.
            state(11 * M, "REVIEWING", "EXECUTING"),
            ev(
                11 * M,
                "NATIVE_WRITE_CONFLICT_WAITING",
                json!({"node":"n2","holder_task":"other"}),
            ),
            ev(12 * M, "NATIVE_WRITE_CONFLICT_WAIT_ENDED", json!({})),
            ev(
                12 * M,
                "OWNER_TASK_PAUSED",
                json!({"previous":"EXECUTING","initiator":"owner"}),
            ),
            state(12 * M, "EXECUTING", "PAUSED"),
            ev(
                14 * M,
                "OWNER_TASK_RESUMED",
                json!({"state":"EXECUTING","initiator":"owner"}),
            ),
            state(14 * M, "PAUSED", "EXECUTING"),
            // 15-16 service-stop pause; 16-18 verifying with a check 16-17.
            ev(
                15 * M,
                "OWNER_TASK_PAUSED",
                json!({"previous":"EXECUTING","initiator":"service_stop"}),
            ),
            state(15 * M, "EXECUTING", "PAUSED"),
            state(16 * M, "PAUSED", "VERIFYING"),
            ev(16 * M, "CHECK_EXECUTION_STARTED", json!({})),
            ev(17 * M, "CHECK_EXECUTION_FINISHED", json!({"exit_code":0})),
            ev(18 * M, "VERIFICATION_FAILED", json!({})),
            // Done at 18 min; the gap until now is not counted.
            state(18 * M, "VERIFYING", "COMPLETED"),
        ]
    }

    #[test]
    fn every_live_minute_is_counted_once_under_its_first_matching_rule() {
        let b = compute(0, &fixture(), 60 * M, false);
        assert_eq!(b.ms_of(Cat::Coordinator), 2 * M);
        // w1 (2-4) is redone; w2 runs 5-9 but 6-7 waits for capacity.
        assert_eq!(b.ms_of(Cat::Redo), 2 * M);
        assert_eq!(b.ms_of(Cat::Worker), 3 * M);
        assert_eq!(b.ms_of(Cat::Capacity), M);
        // Review 9-11 minus 30 s of owner wait; 11-12 file conflict.
        assert_eq!(b.ms_of(Cat::Reviewer), M + 30 * S);
        assert_eq!(b.ms_of(Cat::OwnerWait), 30 * S);
        assert_eq!(b.ms_of(Cat::FileConflict), M);
        assert_eq!(b.ms_of(Cat::PausedOwner), 2 * M);
        assert_eq!(b.ms_of(Cat::PausedService), M);
        assert_eq!(b.ms_of(Cat::PausedUnattributed), 0);
        // 4-5 idle after the failure, 14-15 idle after resume.
        assert_eq!(b.ms_of(Cat::Idle), 2 * M);
        // Verification: the state 16-18.
        assert_eq!(b.ms_of(Cat::Verification), 2 * M);
        assert_eq!(b.wall_ms(), 18 * M, "the completed gap is not counted");
        assert_eq!(b.open, None);
        assert_eq!(
            (
                b.counts.assignments,
                b.counts.review_starts,
                b.counts.retries,
                b.counts.verification_failures
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(
            (
                b.counts.sessions_resumed,
                b.counts.sessions_fresh,
                b.counts.fresh_reasons.get("no_candidate")
            ),
            (1, 3, Some(&2))
        );
        assert_eq!(b.counts.sessions_handoff, 1);
        assert_eq!(
            b.json()["counts"]["firstCapsules"]["compact_handoff"],
            json!({"count":1,"bytes":5000})
        );
        assert_eq!(b.json()["counts"]["freshReasons"]["context_too_large"], 1);
        assert_eq!(b.json()["counts"]["freshReasons"]["no_candidate"], 2);
        assert_eq!(
            (
                b.n[Cat::Worker.ix()],
                b.n[Cat::Redo.ix()],
                b.n[Cat::Reviewer.ix()]
            ),
            (1, 1, 1)
        );
        assert_eq!(
            (b.n[Cat::PausedOwner.ix()], b.n[Cat::PausedService.ix()]),
            (1, 1)
        );
    }

    #[test]
    fn technical_delivery_input_wait_is_counted_until_the_owner_answer() {
        assert!(KINDS.contains(&"RUNTIME_DELIVERY_INPUT_REQUESTED"));
        let events = vec![
            ev(
                M,
                "RUNTIME_DELIVERY_INPUT_REQUESTED",
                json!({"question_id":"delivery"}),
            ),
            state(M, "PLANNING", "WAITING_USER"),
            ev(
                4 * M,
                "USER_ANSWER_RECEIVED",
                json!({"question_id":"delivery"}),
            ),
            state(4 * M, "WAITING_USER", "PLANNING"),
        ];
        let b = compute(0, &events, 5 * M, false);
        assert_eq!(
            (b.ms_of(Cat::OwnerWait), b.n[Cat::OwnerWait.ix()]),
            (3 * M, 1)
        );
    }

    #[test]
    fn a_task_still_waiting_extends_its_open_category_and_a_cache_hit_adds_only_new_time() {
        let events = vec![
            ev(0, "USER_QUESTION_REQUESTED", json!({"question_id":"q"})),
            state(0, "PLANNING", "WAITING_USER"),
        ];
        let b = compute(0, &events, 10 * M, false);
        assert_eq!(
            (b.ms_of(Cat::OwnerWait), b.open),
            (10 * M, Some(Cat::OwnerWait))
        );
        let later = b.extended(15 * M);
        assert_eq!(
            (later.wall_ms(), later.ms_of(Cat::OwnerWait)),
            (15 * M, 15 * M)
        );
        let json = later.json();
        assert_eq!(json["openCategory"], "owner_wait");
        assert_eq!(json["categories"][0]["key"], "owner_wait");
    }

    #[test]
    fn a_pause_without_a_recorded_initiator_is_not_blamed_on_anyone() {
        let events = vec![state(M, "EXECUTING", "PAUSED")];
        let b = compute(0, &events, 3 * M, false);
        assert_eq!(
            (b.ms_of(Cat::PausedUnattributed), b.ms_of(Cat::Idle)),
            (2 * M, M)
        );
    }

    #[test]
    fn an_unclosed_wait_ends_at_the_service_stop_that_followed_it() {
        let events = vec![
            ev(
                0,
                "NATIVE_RESOURCE_WAITING",
                json!({"wait_id":"w","reason":"heavy_command_slot"}),
            ),
            ev(2 * M, "NATIVE_DRIVER_STOPPED", json!({})),
        ];
        let b = compute(0, &events, 5 * M, false);
        assert_eq!((b.ms_of(Cat::Capacity), b.ms_of(Cat::Idle)), (2 * M, 3 * M));
        assert_eq!(
            b.counts.capacity_reasons.get("heavy_command_slot"),
            Some(&(1, 2 * M))
        );
        assert_eq!(
            b.json()["counts"]["capacityReasons"]["heavy_command_slot"]["ms"],
            2 * M
        );
    }

    #[test]
    fn reading_a_store_matches_the_pure_projection() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../cortex-core/src/store/schema.sql"))
            .unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             INSERT INTO tasks VALUES ('t','/fixture','2026-01-01');
             INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
             VALUES ('t','EXECUTING','Fixture','2026-01-01T00:00:00Z','2026-01-01');",
        )
        .unwrap();
        let event = |at: &str, kind: &str, payload: Value| {
            db.execute(
                "INSERT INTO runtime_events(task_id,type,payload_json,actor,created_at) VALUES ('t',?,?,'runtime',?)",
                (kind, payload.to_string(), at),
            )
            .unwrap();
        };
        event(
            "2026-01-01T00:01:00Z",
            "ASSIGNMENT_CREATED",
            json!({"assignment_ref":"a","node":"n"}),
        );
        event(
            "2026-01-01T00:01:00Z",
            "NATIVE_ATTEMPT_DELIVERY",
            json!({"attempt":"w","role":"worker","assignment_ref":"a","stage":"execution"}),
        );
        event(
            "2026-01-01T00:03:00Z",
            "WORKER_COMPLETED",
            json!({"attempt_id":"w"}),
        );
        let start = 1_767_225_600_000i64;
        let b = read(&db, "t", start + 5 * M).unwrap();
        assert_eq!(
            (b.ms_of(Cat::Worker), b.ms_of(Cat::Idle), b.wall_ms()),
            (2 * M, 3 * M, 5 * M)
        );
        let again = read(&db, "t", start + 6 * M).unwrap();
        assert_eq!((again.ms_of(Cat::Idle), again.wall_ms()), (4 * M, 6 * M));
    }
}

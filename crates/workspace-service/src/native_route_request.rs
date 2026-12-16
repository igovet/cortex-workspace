//! `coordinator_route_request`: the coordinator asks for a more capable route and
//! the runtime decides. The argument contract lives in the advertised schema.
//!
//! The tool only records a request and the runtime's decision on it. It never
//! changes a route: an accepted request is applied by the runtime at the start of
//! the coordinator's next turn (`native_runtime::escalation`), the one safe
//! checkpoint, so a running turn is never interrupted. The same module holds the
//! durable escalation state both the tool and that checkpoint read.
use crate::native_routes::auto_policy::{self as auto, Strategy};
use crate::native_runtime::NativeRoutes;
use cortex_core::{
    channels::{self, Credential},
    lifecycle,
    store::executor::StoreExecutor,
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};

pub(super) const TOOL: &str = "coordinator_route_request";
/// An accepted request, waiting for the next coordinator turn.
pub(crate) const REQUESTED: &str = "COORDINATOR_ROUTE_REQUESTED";
/// A refused request or trigger, with its code. Moves the trigger counters.
pub(crate) const REFUSED: &str = "COORDINATOR_ROUTE_REFUSED";
/// One refused `plan_submit`, recorded after the failed write rolled back.
pub(crate) const PLAN_REFUSED: &str = "NATIVE_PLAN_REFUSED";
pub(crate) const ESCALATED: &str = "NATIVE_COORDINATOR_ESCALATED";

/// Refused plans in a row (since the last accepted plan) that escalate; Quality
/// escalates one earlier. A low-confidence classification lowers every threshold by one.
const PLAN_REFUSALS: i64 = 3;
const PLAN_REFUSALS_QUALITY: i64 = 2;
/// Failed verifications since the last passed one that escalate.
const VERIFICATION_FAILURES: i64 = 2;

/// Everything the escalation tool and the checkpoint read about a task. The
/// trigger counters restart at the last Auto escalation or runtime refusal.
#[derive(Clone, Debug)]
pub(crate) struct State {
    /// The task runs in Auto mode (`settings.coordinator.mode`).
    pub auto: bool,
    /// The declared complexity (`low`, `normal`, `high`) of a sprint member whose
    /// route the runtime chose from it (`settings.sprintRoute`, origin `automatic`).
    /// `None` for a manual task and for an explicit owner choice (an owner edit of the
    /// settings replaces them without it).
    pub sprint: Option<String>,
    pub strategy: Strategy,
    pub adaptive: bool,
    /// The resolution record of the route running now (Null when there is none, and
    /// Null for a pin made before the task's latest manual period: a task that
    /// returns to Auto resolves again, it never reuses an old pin).
    pub resolution: Value,
    /// The event that recorded `resolution` (0 when there is none).
    pub resolution_id: i64,
    /// The exact route (`route_id`) the running resolution is pinned to.
    pub route_id: Option<String>,
    /// The task's latest settings event: the settings generation.
    pub settings_id: i64,
    /// The task's pinned settings profile reference (`settings.profile`), Null when it has none.
    pub profile: Value,
    /// An unhandled contradiction between verified worker results (a fingerprint).
    pub contradiction: Option<String>,
    /// A degenerate-turn move changed the route after this resolution was made.
    pub stale: bool,
    /// Capability-raising route changes already taken.
    pub prior_changes: usize,
    /// An accepted request not yet applied: `(event id, payload)`.
    pub pending: Option<(i64, Value)>,
    pub plan_refusals: i64,
    pub verification_failures: i64,
    /// The no-stop ladder reached `escalate_route` since the barrier.
    pub ladder: i64,
}

fn payload(raw: Option<String>) -> Value {
    raw.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

/// The latest escalation the runtime made for an Auto task that still applies:
/// no later settings event left Auto mode. Display and routing read the same row.
pub(crate) fn latest_auto_escalation(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT e.id,e.payload_json FROM runtime_events e
             WHERE e.task_id=?1 AND e.type='NATIVE_COORDINATOR_ESCALATED'
               AND json_extract(e.payload_json,'$.auto')=1
               AND NOT EXISTS (SELECT 1 FROM runtime_events s
                    WHERE s.task_id=?1 AND s.type='NATIVE_TASK_SETTINGS' AND s.id>e.id
                      AND coalesce(json_extract(s.payload_json,'$.settings.coordinator.mode'),'')<>'auto')
             ORDER BY e.id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(id, raw)| (id, payload(Some(raw)))))
}

fn latest(db: &Connection, task: &str, kind: &str) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
            (task, kind),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(id, raw)| (id, payload(Some(raw)))))
}

fn count(db: &Connection, sql: &str, task: &str, barrier: i64) -> CoreResult<i64> {
    Ok(db.query_row(sql, (task, barrier), |r| r.get(0))?)
}

pub(crate) fn state(db: &Connection, task: &str) -> CoreResult<State> {
    let settings = latest(db, task, "NATIVE_TASK_SETTINGS")?;
    let coordinator = settings
        .as_ref()
        .map_or(Value::Null, |(_, s)| s["settings"]["coordinator"].clone());
    let auto = coordinator["mode"] == "auto";
    let strategy = coordinator["strategy"]
        .as_str()
        .and_then(Strategy::parse)
        .unwrap_or_default();
    let adaptive = coordinator["adaptiveEscalation"].as_bool().unwrap_or(true);
    let sprint = settings.as_ref().and_then(|(_, s)| {
        let route = &s["settings"]["sprintRoute"];
        (route["origin"] == "automatic")
            .then(|| route["complexity"].as_str())
            .flatten()
            .filter(|c| matches!(*c, "low" | "normal" | "high"))
            .map(str::to_owned)
    });
    let pin = latest(db, task, "NATIVE_COORDINATOR_ROUTE")?;
    let escalation = latest_auto_escalation(db, task)?;
    let (resolution_id, resolution, route_id) = match (&pin, &escalation) {
        (_, Some((id, e))) if pin.as_ref().is_none_or(|(p, _)| id > p) => (
            *id,
            e["pin"]["resolution"].clone(),
            e["pin"]["route_id"].as_str().map(str::to_owned),
        ),
        (Some((id, p)), _) => (
            *id,
            p["resolution"].clone(),
            p["route_id"].as_str().map(str::to_owned),
        ),
        _ => (0, Value::Null, None),
    };
    let settings_id = settings.as_ref().map_or(0, |(id, _)| *id);
    // A route resolved before the task's latest manual period belongs to that
    // period: Auto never reuses it.
    let manual_id: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_TASK_SETTINGS'
            AND coalesce(json_extract(payload_json,'$.settings.coordinator.mode'),'')<>'auto'",
        [task],
        |r| r.get(0),
    )?;
    let (resolution_id, resolution, route_id) = if resolution_id < manual_id {
        (0, Value::Null, None)
    } else {
        (resolution_id, resolution, route_id)
    };
    let contradiction = contradiction(db, task)?;
    let stale: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='NATIVE_COORDINATOR_ESCALATED'
            AND coalesce(json_extract(payload_json,'$.auto'),0)<>1 AND id>?2 AND id>?3)",
        (task, resolution_id, settings_id),
        |r| r.get(0),
    )?;
    let prior_changes: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_COORDINATOR_ESCALATED'
            AND json_extract(payload_json,'$.auto')=1
            AND coalesce(json_extract(payload_json,'$.kind'),'')<>'availability'",
        [task],
        |r| r.get(0),
    )?;
    let barrier: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?1
            AND ((type='NATIVE_COORDINATOR_ESCALATED' AND json_extract(payload_json,'$.auto')=1)
              OR (type='COORDINATOR_ROUTE_REFUSED' AND json_extract(payload_json,'$.requested_by')='runtime'))",
        [task],
        |r| r.get(0),
    )?;
    let pending: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=?1 AND type='COORDINATOR_ROUTE_REQUESTED'
                AND id>?2 ORDER BY id DESC LIMIT 1",
            (task, barrier),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(State {
        auto,
        sprint,
        strategy,
        adaptive,
        resolution,
        resolution_id,
        route_id,
        settings_id,
        profile: settings
            .as_ref()
            .map_or(Value::Null, |(_, s)| s["settings"]["profile"].clone()),
        contradiction,
        stale,
        prior_changes: prior_changes.max(0) as usize,
        pending: pending.map(|(id, raw)| (id, payload(Some(raw)))),
        plan_refusals: count(
            db,
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_PLAN_REFUSED'
                AND id>max(?2, coalesce((SELECT max(id) FROM runtime_events
                    WHERE task_id=?1 AND type='PLAN_ACCEPTED'),0))",
            task,
            barrier,
        )?,
        verification_failures: count(
            db,
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_FAILED'
                AND id>max(?2, coalesce((SELECT max(id) FROM runtime_events
                    WHERE task_id=?1 AND type='VERIFICATION_PASSED'),0))",
            task,
            barrier,
        )?,
        ladder: count(
            db,
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_CONTINUATION'
                AND json_extract(payload_json,'$.strategy')='escalate_route' AND id>?2",
            task,
            barrier,
        )?,
    })
}

impl State {
    /// What a decision on this state rests on. A request decided on one basis is
    /// recorded only if the basis is unchanged when it is written.
    pub(crate) fn basis(&self) -> (i64, usize, &'static str, bool) {
        (
            self.resolution_id,
            self.prior_changes,
            self.strategy.as_str(),
            self.adaptive,
        )
    }
    /// Everything a checkpoint write rests on (see [`settled_tx`]).
    fn checkpoint_basis(&self) -> (i64, i64, usize, Option<i64>, bool) {
        (
            self.settings_id,
            self.resolution_id,
            self.prior_changes,
            self.pending.as_ref().map(|(id, _)| *id),
            self.stale,
        )
    }
    /// An Auto task that has no resolution of its own yet: a manual task that
    /// entered Auto, a task whose first classification never finished, or one
    /// whose automatic pool was empty when it started.
    pub(crate) fn needs_resolution(&self) -> bool {
        self.auto
            && (!self.resolution.is_object() || self.resolution["source"] == "auto_provisional")
    }
    /// The initial automatic resolution was made under other settings than the
    /// task's current ones, and no escalation or availability move has happened
    /// since: the first route is chosen again under the current strategy.
    pub(crate) fn needs_reselection(&self) -> bool {
        self.auto
            && matches!(
                self.resolution["source"].as_str(),
                Some("auto" | "auto_fallback")
            )
            && (self.resolution["strategy"].as_str() != Some(self.strategy.as_str())
                || self.resolution["adaptive_escalation"].as_bool() != Some(self.adaptive))
    }
    /// An Auto task whose recorded resolution names no route that may run (the
    /// assessed requirement was recorded, but no allowed route covered it): it is
    /// decided again on the holds in force, reusing that classification, and runs
    /// on nothing until a covering route exists.
    pub(crate) fn unrunnable(&self) -> bool {
        self.auto && self.resolution.is_object() && !resolution_runs(&self.resolution)
    }
}

/// Whether an Auto resolution authorizes its route to run. A runtime move of the
/// route (an escalation or an availability fallback) always does: it was decided
/// against the requirement of the task's own resolution. A first resolution does
/// only when it names a route (a selection) that covers the assessed requirement;
/// the strongest route that exists, below it, is recorded but never started. A
/// resolution recorded before `covers` existed answers by its `sufficient` flag.
pub(crate) fn resolution_runs(resolution: &Value) -> bool {
    if resolution["escalation"].is_object() {
        return true;
    }
    let selection = &resolution["selection"];
    selection.is_object()
        && selection["covers"]
            .as_bool()
            .or_else(|| selection["sufficient"].as_bool())
            .unwrap_or(true)
}

/// Whether the task is still in the state `seen` was read in, for the write
/// that follows in the same transaction: the owner's settings, the resolution
/// the running route rests on, the capability-raising changes already taken, the
/// pending request and the degenerate-turn marker all match. A checkpoint decides
/// outside the store and records only through this check, so a newer owner edit
/// or route is never overwritten by an older decision.
///
/// With `holds` (the marks of the availability holds the decision was made on,
/// see [`marked_holds`]) the retained holds must be exactly those too: a hold
/// recorded after the decision was read, or one that expired since, means the
/// decision rested on other availability evidence than the store now has.
pub(crate) fn settled_tx(
    db: &Connection,
    task: &str,
    seen: &State,
    holds: Option<&[i64]>,
) -> CoreResult<Settled> {
    let now = state(db, task)?;
    if now.checkpoint_basis() != seen.checkpoint_basis() {
        return Ok(Settled::StateChanged);
    }
    if let Some(marks) = holds {
        if hold_marks(db)? != marks {
            return Ok(Settled::HoldsChanged);
        }
    }
    Ok(Settled::Current)
}

/// What [`settled_tx`] found when a decision is about to be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// The state and the availability evidence are the ones the decision rested on.
    Current,
    /// The task's own state moved; the decision is dropped and the next checkpoint
    /// decides on the new state.
    StateChanged,
    /// A hold appeared or expired; the decision must be made again on the holds
    /// the store has now.
    HoldsChanged,
}

/// The pinned settings profile reference of a task (`settings.profile`): Null when the task
/// follows the machine files. Worker routing reads it to route under the task's profile.
pub(crate) fn task_profile(store: &cortex_core::Store, task: &str) -> CoreResult<Value> {
    use cortex_core::store::RuntimeRouteEvent;
    Ok(store
        .latest_runtime_route_event(task, RuntimeRouteEvent::Settings)?
        .map_or(Value::Null, |(_, raw)| {
            payload(Some(raw))["settings"]["profile"].clone()
        }))
}

/// The latest settings generation of a task: the id of its last settings event.
pub(crate) fn settings_generation(db: &Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_TASK_SETTINGS'",
        [task],
        |r| r.get(0),
    )?)
}

/// The retained, unexpired availability holds, newest first (the same events the
/// worker routing path reads, `cortex_core::routing::evidence`), together with
/// their marks (the event ids, newest first), read in one statement so they
/// describe the same set. A decision keeps the
/// marks it was made on, and the write that records it compares them again
/// ([`settled_tx`]).
pub(crate) fn marked_holds(db: &Connection) -> CoreResult<(Vec<Value>, Vec<i64>)> {
    let mut stmt = db.prepare(
        "SELECT id,payload_json FROM runtime_events WHERE type='ROUTE_UNAVAILABLE'
            AND julianday(json_extract(payload_json,'$.expires_at'))>julianday('now') ORDER BY id DESC",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let (mut payloads, mut marks) = (Vec::new(), Vec::new());
    for row in rows {
        let (id, raw) = row?;
        payloads.push(serde_json::from_str(&raw)?);
        marks.push(id);
    }
    Ok((payloads, marks))
}

/// The marks of the holds in force now (see [`marked_holds`]).
pub(crate) fn hold_marks(db: &Connection) -> CoreResult<Vec<i64>> {
    Ok(marked_holds(db)?.1)
}

/// The references that name this task's own evidence: a report published in this
/// task, or the assignment of a worker that returned a result in it. Returns the
/// valid references and the rest; only a valid reference counts as evidence.
pub(crate) fn resolve_evidence(
    db: &Connection,
    task: &str,
    refs: &[Value],
) -> CoreResult<(Vec<String>, Vec<String>)> {
    let (mut valid, mut unresolved) = (Vec::<String>::new(), Vec::<String>::new());
    for r in refs.iter().filter_map(Value::as_str) {
        if valid.iter().chain(&unresolved).any(|seen| seen == r) {
            continue;
        }
        let found: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM reports WHERE id=?2 AND task_id=?1)
                OR EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1 AND assignment_ref=?2
                    AND result_json IS NOT NULL)",
            (task, r),
            |row| row.get(0),
        )?;
        if found {
            valid.push(r.to_owned());
        } else {
            unresolved.push(r.to_owned());
        }
    }
    Ok((valid, unresolved))
}

/// A contradiction between the verified results of this plan revision that no
/// route change or refusal has answered yet: one worker's verified check passed
/// and another worker's verified check of the same name failed at the same
/// observed checkout digest, and the failure was not closed by a later passing
/// rerun. Unverified claims, different digests, different names and a single
/// worker's own retries are ordinary disagreement or absent evidence, never
/// a contradiction. Returns a fingerprint that identifies it.
pub(crate) fn contradiction(db: &Connection, task: &str) -> CoreResult<Option<String>> {
    let mut stmt = db.prepare(
        "SELECT n.assignment_ref,n.result_json FROM runtime_nodes n
            JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
            WHERE n.task_id=?1 AND n.status IN ('completed','failed')
              AND n.assignment_ref IS NOT NULL AND n.result_json IS NOT NULL
            ORDER BY n.node_id",
    )?;
    let rows = stmt.query_map([task], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    // (digest, name) -> assignments with a verified pass / an open verified failure
    let mut seen: std::collections::BTreeMap<(String, String), (Vec<String>, Vec<String>)> =
        std::collections::BTreeMap::new();
    for row in rows {
        let (assignment, raw) = row?;
        let Ok(result) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        for check in result["checks"].as_array().into_iter().flatten() {
            let (Some(name), Some(digest)) =
                (check["name"].as_str(), check["revision_digest"].as_str())
            else {
                continue;
            };
            if check["evidence_strength"] != "verified" {
                continue;
            }
            let entry = seen
                .entry((digest.to_owned(), name.to_owned()))
                .or_default();
            match check["outcome"].as_str() {
                Some("passed") => entry.0.push(assignment.clone()),
                Some("failed")
                    if check.get("closed_by").is_none() && check.get("closed_as").is_none() =>
                {
                    entry.1.push(assignment.clone())
                }
                _ => {}
            }
        }
    }
    for ((digest, name), (passed, failed)) in seen {
        if !passed.iter().any(|p| failed.iter().any(|f| f != p)) {
            continue;
        }
        let fingerprint = format!("{}:{}", digest.chars().take(16).collect::<String>(), name);
        let answered: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type IN (?3,?4)
                AND json_extract(payload_json,'$.contradiction')=?2)",
            (task, &fingerprint, ESCALATED, REFUSED),
            |r| r.get(0),
        )?;
        if !answered {
            return Ok(Some(fingerprint));
        }
    }
    Ok(None)
}

/// Why this state refuses a coordinator's request before any route is considered.
pub(crate) fn pre_check(state: &State) -> Result<(), &'static str> {
    if !state.auto || !state.resolution.is_object() {
        return Err("owner_pinned_route");
    }
    if !state.adaptive {
        return Err("escalation_disabled");
    }
    if state.pending.is_some() {
        return Err("request_pending");
    }
    if state.stale {
        return Err("route_unavailable");
    }
    Ok(())
}

/// The runtime trigger that fires now, if any. Never under Fast (escalation is
/// armed only on request there), never while a request is pending, never without
/// Auto mode and the task's escalation setting.
pub(crate) fn trigger(state: &State) -> Option<&'static str> {
    if pre_check(state).is_err() || state.strategy == Strategy::Fast {
        return None;
    }
    let low_confidence = state.resolution["classification"]["confidence"]
        .as_f64()
        .is_some_and(|c| c < auto::LOW_CONFIDENCE);
    let armed = |threshold: i64| {
        if low_confidence {
            (threshold - 1).max(1)
        } else {
            threshold
        }
    };
    let plans = if state.strategy == Strategy::Quality {
        PLAN_REFUSALS_QUALITY
    } else {
        PLAN_REFUSALS
    };
    if state.ladder >= 1 {
        Some("fix_loop_escalated")
    } else if state.verification_failures >= armed(VERIFICATION_FAILURES) {
        Some("failed_verification")
    } else if state.plan_refusals >= armed(plans) {
        Some("plan_refusals")
    } else if state.contradiction.is_some() {
        Some("contradictory_results")
    } else {
        None
    }
}

fn hint(code: &str) -> &'static str {
    match code {
        "owner_pinned_route" => "The owner chose this task's coordinator, so the runtime does not change it.",
        "escalation_disabled" => "Adaptive escalation is off for this task. Continue on the current route.",
        "request_pending" => "An earlier request was already accepted and applies at your next turn.",
        "limit_reached" => "This task already used its route changes. Continue on the current route or ask the owner.",
        "evidence_missing" => "Name the published report or worker result of this task that shows why, in evidence. A reference that is not a report or worker result of this task does not count.",
        "state_changed" => "The task's route or settings changed while the request was decided. Ask again if it is still needed.",
        "no_adequate_fallback" => "The running route is unavailable and no allowed route meets the same requirement right now.",
        "already_at_ceiling" => "No more capable effort or model is allowed for this coordinator.",
        "no_sufficient_route" => "No allowed route is more capable than the current one.",
        "quota_exhausted_for_target" => "A route that capable exists but its provider limit is exhausted right now.",
        "not_an_escalation" => "The named tier is not above the current route. Pick a higher one.",
        "route_unavailable" => "The current route cannot be raised right now. Continue; the runtime handles availability.",
        _ => "The runtime did not change the route. Continue on the current route.",
    }
}

fn refusal_reply(code: &str) -> Value {
    json!({"decision":"refused","code":code,"note":hint(code)})
}

/// Record a refusal. `requested_by` is `coordinator` or `runtime`; a runtime
/// refusal restarts the trigger counters so one refusal is not retried every turn.
pub(crate) fn refuse_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    code: &str,
    requested_by: &str,
    detail: Value,
) -> CoreResult<()> {
    let mut record = json!({"code":code,"requested_by":requested_by,"reply":refusal_reply(code)});
    if let (Some(into), Some(from)) = (record.as_object_mut(), detail.as_object()) {
        for (k, v) in from {
            into.insert(k.clone(), v.clone());
        }
    }
    lifecycle::event_tx(db, task, REFUSED, record)?;
    Ok(())
}

/// Record one refused `plan_submit` of a coordinator (a content refusal; never
/// an infrastructure failure). Best effort: the caller ignores a failure.
pub(crate) fn plan_refused_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    code: &str,
) -> CoreResult<()> {
    lifecycle::event_tx(db, task, PLAN_REFUSED, json!({"code":code}))?;
    Ok(())
}

/// Whether a refused `plan_submit` counts toward the repeated-refusal trigger:
/// the plan was refused for its content, not for the channel, host or authority.
pub(crate) fn counts_as_plan_refusal(code: &str) -> bool {
    !(code.starts_with("native_")
        || code.starts_with("channel_")
        || code.starts_with("gateway_")
        || matches!(
            code,
            "tool_refused" | "invalid_request_key" | "request_key_conflict"
        ))
}

/// The recorded reply of an earlier call with this key. With `args` (the
/// normalized arguments of this call) a key reused for different arguments is a
/// conflict, never the old reply.
fn replay(
    db: &Connection,
    task: &str,
    key: &str,
    args: Option<&Value>,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1
                AND type IN ('COORDINATOR_ROUTE_REQUESTED','COORDINATOR_ROUTE_REFUSED')
                AND json_extract(payload_json,'$.requested_by')='coordinator'
                AND json_extract(payload_json,'$.request_key')=?2
             ORDER BY id DESC LIMIT 1",
            (task, key),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let record = payload(Some(raw));
    if let (Some(args), Some(recorded)) = (args, record.get("args")) {
        if recorded != args {
            return Err(CoreError::Refused("request_key_conflict"));
        }
    }
    Ok(Some(record["reply"].clone()))
}

/// The arguments of one call in the form that identifies it for replay.
fn normalized(args: &Value) -> Value {
    json!({"target":args["target"],"target_tier":args.get("target_tier").cloned().unwrap_or(Value::Null),
        "reason":args["reason"],"evidence":args.get("evidence").cloned().unwrap_or_else(|| json!([]))})
}

enum Phase {
    Done(Value),
    Decide {
        task: String,
        state: State,
        /// The evidence references that name this task's own reports or worker results.
        evidence: Vec<String>,
        unresolved: Vec<String>,
        holds: Vec<Value>,
        /// The marks of `holds`: the write that records the decision requires them unchanged.
        marks: Vec<i64>,
    },
}

/// Decisions made again because an availability hold appeared or expired while
/// one was being made; the last one that still meets a change is refused as
/// `state_changed`, never recorded on stale availability evidence.
const DECISION_ATTEMPTS: usize = 3;

pub(super) async fn execute(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    routes: Option<Arc<dyn NativeRoutes>>,
    root: PathBuf,
    arguments: Value,
) -> CoreResult<Value> {
    for attempt in 1..=DECISION_ATTEMPTS {
        if let Some(reply) = execute_once(
            executor.clone(),
            credential.clone(),
            routes.clone(),
            root.clone(),
            arguments.clone(),
            attempt == DECISION_ATTEMPTS,
        )
        .await?
        {
            return Ok(reply);
        }
    }
    Err(CoreError::Refused("state_changed"))
}

/// One decision. `None`: the retained holds changed between the read the decision
/// was made on and its write, so nothing was recorded and it must be made again
/// (never `None` when `last`).
async fn execute_once(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    routes: Option<Arc<dyn NativeRoutes>>,
    root: PathBuf,
    arguments: Value,
    last: bool,
) -> CoreResult<Option<Value>> {
    let (c, args) = (credential.clone(), arguments.clone());
    let phase = executor
        .write(move |db| {
            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if i.role != "coordinator" || i.stage.is_some() {
                return Err(CoreError::Refused("tool_refused"));
            }
            let tools =
                cortex_engine::schema::catalogue(&i.role, i.profile.as_deref(), i.stage.as_deref())
                    .map_err(|_| CoreError::Refused("tool_refused"))?;
            let tool = tools
                .iter()
                .find(|t| t["name"] == TOOL)
                .ok_or(CoreError::Refused("tool_refused"))?;
            cortex_engine::schema::validate(&tool["inputSchema"], &args)
                .map_err(|_| CoreError::Refused("invalid_arguments"))?;
            let key = args["request_key"].as_str().unwrap_or_default();
            let identity = normalized(&args);
            if let Some(reply) = replay(db, &i.task, key, Some(&identity))? {
                return Ok(Phase::Done(reply));
            }
            if (args["target"] == "tier") != args.get("target_tier").is_some()
                || args["reason"].as_str().is_none_or(|r| r.trim().is_empty())
            {
                return Err(CoreError::Refused("invalid_arguments"));
            }
            let state = state(db, &i.task)?;
            if let Err(code) = pre_check(&state) {
                let detail = json!({"request_key":key,"target":args["target"],"args":identity});
                refuse_tx(db, &i.task, code, "coordinator", detail)?;
                return Ok(Phase::Done(refusal_reply(code)));
            }
            // Only a reference to this task's own evidence counts toward the gates.
            let refs: Vec<Value> = args["evidence"].as_array().cloned().unwrap_or_default();
            let (evidence, unresolved) = resolve_evidence(db, &i.task, &refs)?;
            let (holds, marks) = marked_holds(db)?;
            Ok(Phase::Decide {
                task: i.task,
                state,
                evidence,
                unresolved,
                holds,
                marks,
            })
        })?
        .await
        .map_err(|_| CoreError::Refused("native_host_closed"))??;
    let (task, state, evidence, unresolved, holds, marks) = match phase {
        Phase::Done(reply) => return Ok(Some(reply)),
        Phase::Decide {
            task,
            state,
            evidence,
            unresolved,
            holds,
            marks,
        } => (task, state, evidence, unresolved, holds, marks),
    };
    let basis = state.basis();
    let ask = json!({
        "resolution": state.resolution,
        "kind": arguments["target"],
        "target_tier": arguments.get("target_tier").cloned().unwrap_or(Value::Null),
        "evidence": evidence.len(),
        "prior_changes": state.prior_changes,
        "requested_by": "coordinator",
        "trigger": Value::Null,
        "strategy": state.strategy.as_str(),
        "adaptive": state.adaptive,
        "route_id": state.route_id,
        "holds": holds,
    });
    let decision = match routes {
        Some(routes) => routes.coordinator_escalation(&root, &ask),
        None => Err(CoreError::Refused("route_escalation_unavailable")),
    };
    let key = arguments["request_key"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (c, args) = (credential, arguments);
    executor
        .write(move |db| {
            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if i.role != "coordinator" || i.stage.is_some() || i.task != task {
                return Err(CoreError::Refused("tool_refused"));
            }
            // The decision was made outside this transaction. A concurrent call with
            // the same key, or any change of the state it rested on, is settled here
            // before anything is recorded.
            let identity = normalized(&args);
            if let Some(reply) = replay(db, &i.task, &key, Some(&identity))? {
                return Ok(Some(reply));
            }
            let detail = json!({"request_key":key,"target":args["target"],
                "target_tier":args.get("target_tier").cloned().unwrap_or(Value::Null),
                "reason":args["reason"],"evidence":evidence,"unresolved_evidence":unresolved,
                "args":identity,"resolution_event":basis.0});
            let now = self::state(db, &i.task)?;
            if let Err(code) = pre_check(&now) {
                refuse_tx(db, &i.task, code, "coordinator", detail)?;
                return Ok(Some(refusal_reply(code)));
            }
            if now.basis() != basis {
                refuse_tx(db, &i.task, "state_changed", "coordinator", detail)?;
                return Ok(Some(refusal_reply("state_changed")));
            }
            // The decision rests on the availability holds read before it was made. A
            // hold recorded (or expired) since is evidence it never saw: the decision is
            // made again, and only the last attempt is refused instead.
            if hold_marks(db)? != marks {
                if !last {
                    return Ok(None);
                }
                refuse_tx(db, &i.task, "state_changed", "coordinator", detail)?;
                return Ok(Some(refusal_reply("state_changed")));
            }
            let decision = match decision {
                Ok(d) if d["accepted"] == true => d,
                Ok(d) => {
                    let code = d["code"].as_str().unwrap_or("no_sufficient_route").to_owned();
                    refuse_tx(db, &i.task, &code, "coordinator", detail)?;
                    return Ok(Some(refusal_reply(&code)));
                }
                Err(error) => {
                    let code = error.code();
                    refuse_tx(db, &i.task, code, "coordinator", detail)?;
                    return Ok(Some(refusal_reply(code)));
                }
            };
            let reply = json!({
                "decision": "accepted",
                "effective": "next_turn",
                "kind": decision["kind"],
                "to": {"model":decision["to"]["model"],"effort":decision["to"]["effort"]},
                "note": "The runtime moves this task's coordinator at the start of your next turn. Record your progress in the task now and end this turn; do not repeat finished work.",
            });
            let mut record = json!({
                "requested_by": "coordinator",
                "kind": decision["kind"],
                "pin": decision["pin"],
                "from": decision["from"],
                "to": decision["to"],
                "capability": decision["capability"],
                "reply": reply,
            });
            if let (Some(into), Some(from)) = (record.as_object_mut(), detail.as_object()) {
                for (k, v) in from {
                    into.insert(k.clone(), v.clone());
                }
            }
            lifecycle::event_tx(db, &i.task, REQUESTED, record)?;
            Ok(Some(reply))
        })?
        .await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_core::{OpenMode, ProjectKey, Store, StoreChannel};

    fn store() -> (Store, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "route-request-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "Work", "owner")
            .unwrap();
        (store, root)
    }

    fn settings(db: &rusqlite::Transaction<'_>, mode: &str, strategy: &str, adaptive: bool) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"model":"m","effort":"","mode":"auto","language":"en",
                "coordinator":{"mode":mode,"strategy":strategy,"adaptiveEscalation":adaptive}},
                "activation":"initial"}),
        )
        .unwrap();
    }

    fn resolved(db: &rusqlite::Transaction<'_>, confidence: f64) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COORDINATOR_ROUTE",
            json!({"route_id":"xr_a","parameters":{"thought_level":"high"},
                "resolution":{"source":"auto","strategy":"balanced",
                    "classification":{"confidence":confidence},
                    "difficulty":{"tier":"deep","required_capability":6},
                    "selection":{"engine":"codex-acp","model":"sol","effort":"high"}}}),
        )
        .unwrap();
    }

    fn event(db: &rusqlite::Transaction<'_>, kind: &str, payload: Value) {
        lifecycle::event_tx(db, "t", kind, payload).unwrap();
    }

    #[test]
    fn a_manual_task_or_a_disabled_setting_refuses_before_any_route_is_considered() {
        let (store, root) = store();
        store
            .write(|db| {
                // No coordinator settings at all (every older client): never escalated.
                resolved(db, 0.9);
                let s = state(db, "t")?;
                assert!(!s.auto);
                assert_eq!(pre_check(&s), Err("owner_pinned_route"));
                assert_eq!(trigger(&s), None);
                settings(db, "manual", "balanced", true);
                assert_eq!(pre_check(&state(db, "t")?), Err("owner_pinned_route"));
                settings(db, "auto", "balanced", false);
                // The pin made before the manual period is not an Auto resolution.
                let s = state(db, "t")?;
                assert_eq!(pre_check(&s), Err("owner_pinned_route"));
                assert!(s.needs_resolution());
                resolved(db, 0.9);
                let s = state(db, "t")?;
                assert_eq!(pre_check(&s), Err("escalation_disabled"));
                assert_eq!(trigger(&s), None);
                settings(db, "auto", "balanced", true);
                assert_eq!(pre_check(&state(db, "t")?), Ok(()));
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeated_plan_refusals_since_the_last_accepted_plan_trigger_once() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                event(db, PLAN_REFUSED, json!({"code":"plan_outcome_dropped"}));
                event(db, PLAN_REFUSED, json!({"code":"dependency_cycle"}));
                assert_eq!(trigger(&state(db, "t")?), None);
                event(db, PLAN_REFUSED, json!({"code":"dependency_cycle"}));
                assert_eq!(trigger(&state(db, "t")?), Some("plan_refusals"));
                // An accepted plan resets the run of refusals.
                event(db, "PLAN_ACCEPTED", json!({"revision":1}));
                assert_eq!(trigger(&state(db, "t")?), None);
                // A runtime refusal (the trigger found nothing to move to) restarts the counters.
                event(db, PLAN_REFUSED, json!({"code":"a"}));
                event(db, PLAN_REFUSED, json!({"code":"b"}));
                event(db, PLAN_REFUSED, json!({"code":"c"}));
                assert_eq!(trigger(&state(db, "t")?), Some("plan_refusals"));
                refuse_tx(
                    db,
                    "t",
                    "already_at_ceiling",
                    "runtime",
                    json!({"trigger":"plan_refusals"}),
                )
                .unwrap();
                assert_eq!(trigger(&state(db, "t")?), None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn strategy_and_confidence_move_the_thresholds_and_fast_never_self_escalates() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "quality", true);
                resolved(db, 0.9);
                event(db, PLAN_REFUSED, json!({"code":"a"}));
                assert_eq!(trigger(&state(db, "t")?), None);
                event(db, PLAN_REFUSED, json!({"code":"b"}));
                // Quality escalates one refusal earlier.
                assert_eq!(trigger(&state(db, "t")?), Some("plan_refusals"));
                // A low-confidence classification lowers the threshold by one.
                settings(db, "auto", "balanced", true);
                resolved(db, 0.4);
                assert_eq!(trigger(&state(db, "t")?), Some("plan_refusals"));
                // Fast is armed only by an explicit request.
                settings(db, "auto", "fast", true);
                assert_eq!(trigger(&state(db, "t")?), None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_verifications_and_the_escalating_rung_trigger_and_a_pass_resets() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                event(db, "VERIFICATION_FAILED", json!({"revision":1}));
                assert_eq!(trigger(&state(db, "t")?), None);
                event(db, "VERIFICATION_FAILED", json!({"revision":2}));
                assert_eq!(trigger(&state(db, "t")?), Some("failed_verification"));
                event(db, "VERIFICATION_PASSED", json!({"revision":3}));
                assert_eq!(trigger(&state(db, "t")?), None);
                event(
                    db,
                    "AUTOMATIC_CONTINUATION",
                    json!({"strategy":"repair","count":1}),
                );
                assert_eq!(trigger(&state(db, "t")?), None);
                event(
                    db,
                    "AUTOMATIC_CONTINUATION",
                    json!({"strategy":"escalate_route","count":2}),
                );
                assert_eq!(trigger(&state(db, "t")?), Some("fix_loop_escalated"));
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_pending_request_blocks_new_ones_and_an_applied_escalation_clears_it() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                event(
                    db,
                    REQUESTED,
                    json!({"requested_by":"coordinator","request_key":"k",
                    "reply":{"decision":"accepted"},"pin":{"route_id":"xr_b"}}),
                );
                let s = state(db, "t")?;
                assert!(s.pending.is_some());
                assert_eq!(pre_check(&s), Err("request_pending"));
                assert_eq!(trigger(&s), None);
                assert_eq!(
                    replay(db, "t", "k", None)?,
                    Some(json!({"decision":"accepted"}))
                );
                assert_eq!(replay(db, "t", "other", None)?, None);
                event(
                    db,
                    ESCALATED,
                    json!({"auto":true,"kind":"effort","pin":{"route_id":"xr_b",
                    "parameters":{"thought_level":"xhigh"},
                    "resolution":{"source":"escalation","selection":{"effort":"xhigh"}}}}),
                );
                let s = state(db, "t")?;
                assert!(s.pending.is_none());
                assert_eq!(s.prior_changes, 1);
                // The running resolution is now the escalated one.
                assert_eq!(s.resolution["source"], "escalation");
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_escalation_survives_a_settings_edit_but_not_a_switch_to_manual() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                event(
                    db,
                    ESCALATED,
                    json!({"auto":true,"kind":"model","pin":{"route_id":"xr_b",
                    "parameters":{},"resolution":{"source":"escalation"}}}),
                );
                // The owner changes only the strategy: the escalation stays.
                settings(db, "auto", "quality", true);
                assert!(latest_auto_escalation(db, "t")?.is_some());
                // The owner takes manual control: the escalation no longer applies.
                settings(db, "manual", "quality", true);
                assert!(latest_auto_escalation(db, "t")?.is_none());
                // Going back to Auto does not resurrect it.
                settings(db, "auto", "quality", true);
                assert!(latest_auto_escalation(db, "t")?.is_none());
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_degenerate_turn_move_makes_the_recorded_route_stale() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                assert!(!state(db, "t")?.stale);
                event(
                    db,
                    ESCALATED,
                    json!({"pin":{"route_id":"xr_other"},"reason":"native_turn_degenerate"}),
                );
                let s = state(db, "t")?;
                assert!(s.stale);
                assert_eq!(pre_check(&s), Err("route_unavailable"));
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_content_refusals_of_a_plan_count() {
        assert!(counts_as_plan_refusal("dependency_cycle"));
        assert!(counts_as_plan_refusal("plan_outcome_dropped"));
        assert!(!counts_as_plan_refusal("native_host_closed"));
        assert!(!counts_as_plan_refusal("channel_identity_changed"));
        assert!(!counts_as_plan_refusal("tool_refused"));
    }

    fn check(name: &str, outcome: &str, digest: &str) -> Value {
        json!({"name":name,"outcome":outcome,"evidence_strength":"verified",
            "revision_digest":digest,"tool_call_ref":"native-command:x"})
    }

    fn node(db: &rusqlite::Transaction<'_>, id: &str, assignment: &str, checks: Vec<Value>) {
        db.execute(
            "INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref,result_json)
             VALUES ('t',1,?1,'worker-general','o','[]','[]','execution','completed',?2,?3)",
            (id, assignment, json!({"checks":checks}).to_string()),
        )
        .unwrap();
    }

    /// The contradiction signal for two workers' checks, in a fresh task.
    fn contradiction_of(a: Vec<Value>, b: Vec<Value>) -> (Option<String>, Option<&'static str>) {
        let (store, root) = store();
        let seen = store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                db.execute("UPDATE runtime_tasks SET revision=1 WHERE task_id='t'", [])?;
                node(db, "a", "asg-a", a);
                node(db, "b", "asg-b", b);
                let s = state(db, "t")?;
                Ok((s.contradiction.clone(), trigger(&s)))
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
        seen
    }

    #[test]
    fn only_verified_opposite_outcomes_at_one_digest_are_a_contradiction() {
        // A verified pass and a verified, unclosed failure of the same check at the
        // same checkout digest, by two workers: the runtime signal.
        let (found, trigger) = contradiction_of(
            vec![check("unit tests", "passed", "d1")],
            vec![check("unit tests", "failed", "d1")],
        );
        assert!(found.is_some());
        assert_eq!(trigger, Some("contradictory_results"));
        // Ordinary disagreement or absent evidence promotes nothing.
        for (a, b) in [
            // another digest: a different state of the checkout
            (
                check("unit tests", "passed", "d1"),
                check("unit tests", "failed", "d2"),
            ),
            // another check
            (
                check("unit tests", "passed", "d1"),
                check("lint", "failed", "d1"),
            ),
            // the same outcome
            (
                check("unit tests", "passed", "d1"),
                check("unit tests", "passed", "d1"),
            ),
            // an unverified claim
            (check("unit tests", "passed", "d1"), {
                let mut c = check("unit tests", "failed", "d1");
                c["evidence_strength"] = json!("none");
                c
            }),
            // a failure that a later passing rerun closed
            (check("unit tests", "passed", "d1"), {
                let mut c = check("unit tests", "failed", "d1");
                c["closed_by"] = json!("native-command:y");
                c
            }),
            // a missing digest
            (check("unit tests", "passed", "d1"), {
                let mut c = check("unit tests", "failed", "d1");
                c.as_object_mut().unwrap().remove("revision_digest");
                c
            }),
        ] {
            let (found, trigger) = contradiction_of(vec![a], vec![b]);
            assert_eq!((found, trigger), (None, None));
        }
        // One worker's own pass and failure is a retry, not a contradiction between results.
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                db.execute("UPDATE runtime_tasks SET revision=1 WHERE task_id='t'", [])?;
                node(
                    db,
                    "a",
                    "asg-a",
                    vec![check("x", "passed", "d"), check("x", "failed", "d")],
                );
                assert_eq!(state(db, "t")?.contradiction, None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_answered_contradiction_does_not_trigger_again() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                db.execute("UPDATE runtime_tasks SET revision=1 WHERE task_id='t'", [])?;
                node(db, "a", "asg-a", vec![check("unit", "passed", "d1")]);
                node(db, "b", "asg-b", vec![check("unit", "failed", "d1")]);
                let fingerprint = state(db, "t")?.contradiction.expect("contradiction");
                refuse_tx(
                    db,
                    "t",
                    "already_at_ceiling",
                    "runtime",
                    json!({"trigger":"contradictory_results","contradiction":fingerprint}),
                )
                .unwrap();
                let s = state(db, "t")?;
                assert_eq!(s.contradiction, None);
                assert_eq!(trigger(&s), None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_this_tasks_own_reports_and_worker_results_count_as_evidence() {
        let (store, root) = store();
        lifecycle::TaskMachine::new(&store)
            .create("other", "Elsewhere", "owner")
            .unwrap();
        store
            .write(|db| {
                for (id, task) in [("r_aaaaaaaaaaaa", "t"), ("r_bbbbbbbbbbbb", "other")] {
                    db.execute(
                        "INSERT INTO reports (id,task_id,kind,filename,created_at) VALUES (?1,?2,'report','a.md','2026-12-05T00:00:00Z')",
                        (id, task),
                    )?;
                }
                node(db, "a", "asg-a", vec![]);
                db.execute(
                    "INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                     VALUES ('t',1,'running','worker-general','o','[]','[]','execution','running','asg-running')",
                    [],
                )?;
                let refs = ["r_aaaaaaaaaaaa", "r_bbbbbbbbbbbb", "nope", "asg-a", "asg-running", "r_aaaaaaaaaaaa"]
                    .map(Value::from);
                let (valid, unresolved) = resolve_evidence(db, "t", &refs)?;
                // A report of another task, an invented id and a worker with no result do not count.
                assert_eq!(valid, ["r_aaaaaaaaaaaa", "asg-a"]);
                assert_eq!(unresolved, ["r_bbbbbbbbbbbb", "nope", "asg-running"]);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_key_reused_for_other_arguments_is_a_conflict_and_the_same_arguments_replay() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                let first = normalized(
                    &json!({"target":"effort","reason":"wider","evidence":["r_aaaaaaaaaaaa"]}),
                );
                event(
                    db,
                    REFUSED,
                    json!({"requested_by":"coordinator","request_key":"k",
                    "reply":{"decision":"refused"},"args":first}),
                );
                assert_eq!(
                    replay(db, "t", "k", Some(&first))?,
                    Some(json!({"decision":"refused"}))
                );
                let changed = normalized(&json!({"target":"model","reason":"wider"}));
                assert_eq!(
                    replay(db, "t", "k", Some(&changed)).unwrap_err().code(),
                    "request_key_conflict"
                );
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_request_decided_on_one_basis_is_recorded_only_on_the_same_basis() {
        let (store, root) = store();
        store
            .write(|db| {
                settings(db, "auto", "balanced", true);
                resolved(db, 0.9);
                let decided = state(db, "t")?.basis();
                // The owner switches off escalation, or changes strategy, while the decision runs.
                settings(db, "auto", "balanced", false);
                assert_ne!(state(db, "t")?.basis(), decided);
                settings(db, "auto", "quality", true);
                assert_ne!(state(db, "t")?.basis(), decided);
                // A route move since the decision changes it too.
                settings(db, "auto", "balanced", true);
                assert_eq!(state(db, "t")?.basis(), decided);
                event(
                    db,
                    ESCALATED,
                    json!({"auto":true,"kind":"effort","pin":{"route_id":"xr_b",
                    "parameters":{},"resolution":{"source":"escalation"}}}),
                );
                assert_ne!(state(db, "t")?.basis(), decided);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_task_entering_auto_or_changing_strategy_needs_a_resolution_of_its_own() {
        let (store, root) = store();
        store
            .write(|db| {
                // A manual task's pin carries no Auto resolution.
                settings(db, "manual", "balanced", true);
                event(
                    db,
                    "NATIVE_COORDINATOR_ROUTE",
                    json!({"route_id":"xr_m","parameters":{}}),
                );
                settings(db, "auto", "balanced", true);
                assert!(state(db, "t")?.needs_resolution());
                // An Auto resolution from before a manual period is not reused either.
                resolved(db, 0.9);
                assert!(!state(db, "t")?.needs_resolution());
                settings(db, "manual", "balanced", true);
                settings(db, "auto", "balanced", true);
                let s = state(db, "t")?;
                assert!(s.needs_resolution() && !s.needs_reselection());
                assert_eq!(s.resolution_id, 0);
                // Resolved under Auto: nothing is due.
                resolved(db, 0.9);
                assert!(!state(db, "t")?.needs_resolution());
                // The strategy is edited afterwards: the initial route is chosen again.
                settings(db, "auto", "quality", true);
                assert!(state(db, "t")?.needs_reselection());
                // An unfinished classification is also unresolved.
                event(
                    db,
                    "NATIVE_COORDINATOR_ROUTE",
                    json!({"route_id":"xr_a","parameters":{},
                    "resolution":{"source":"auto_provisional","strategy":"quality"}}),
                );
                assert!(state(db, "t")?.needs_resolution());
                // The generation moves with every settings event.
                let before = settings_generation(db, "t")?;
                settings(db, "auto", "fast", true);
                assert!(settings_generation(db, "t")? > before);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

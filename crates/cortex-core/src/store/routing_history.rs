//! Local routing history: what the models and efforts that Cortex routed work to
//! actually achieved on this project.
//!
//! Every outcome row is **derived from the task's own recorded events** when the
//! task reaches a terminal state, in the same transaction as that state change
//! (`record_best_effort`, called from `lifecycle::event_tx`). Nothing is
//! measured separately and nothing is assumed: a figure that the events do not
//! carry (tokens, duration) stays `NULL`, never `0`.
//!
//! * `routing_outcomes`: one row per routed coordinator segment and per
//!   worker or review route selection. Keyed by `(task, scope, route event)`, so
//!   recording a task again (after a reopen) replaces its rows instead of
//!   counting them twice. Removed with the task (`store/retention.rs`).
//! * `routing_cells`: exponentially decayed sums per
//!   `(scope, task type, engine, model, effort)`, updated incrementally from each
//!   outcome row. They survive the task's retention, so history outlives the
//!   raw rows. A cell holds sums valid at its `last_at`; a read decays them to
//!   the reading time with a [`HALF_LIFE_DAYS`] half-life.
//!
//! The group is additive in format 12: `CREATE ... IF NOT EXISTS` under a writable
//! `Initialize`, no format change. Read-only and inspection opens tolerate its
//! absence (`cells` returns nothing). Recording never blocks settlement: a failure
//! rolls back only this module's own savepoint.
use crate::CoreResult;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub(crate) const SCHEMA: &str = include_str!("routing_history.sql");

/// Weight of an observation halves after this many days.
pub const HALF_LIFE_DAYS: f64 = 30.0;
const DAY: f64 = 86_400.0;
/// Upper bound on the events one derivation reads: history is never worth an
/// unbounded scan inside a state-change transaction.
const MAX_EVENTS: i64 = 20_000;

/// Decayed sums of one routing cell, valid at the time they were read.
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub scope: String,
    pub task_type: String,
    pub engine: String,
    pub model: String,
    pub effort: String,
    /// Effective number of observations.
    pub weight: f64,
    /// Effective number of first-pass successes.
    pub ok: f64,
    pub rework: f64,
    pub review_fail: f64,
    pub token_sum: f64,
    pub token_weight: f64,
    pub duration_sum: f64,
    pub duration_weight: f64,
}

/// The multiplier that moves a sum from `from` to `to` (epoch seconds).
pub fn decay(from: f64, to: f64) -> f64 {
    if to <= from {
        1.0
    } else {
        0.5_f64.powf((to - from) / (HALF_LIFE_DAYS * DAY))
    }
}

/// Epoch seconds of an RFC 3339 timestamp as the runtime writes them.
pub fn epoch(at: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|d| d.timestamp_millis() as f64 / 1000.0)
}

pub fn now_epoch() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn table_exists(db: &Connection, name: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )?)
}

/// Every cell with its sums decayed to `now`. Empty when the store has no
/// history group (an older store opened read-only).
pub fn cells(db: &Connection, now: f64) -> CoreResult<Vec<Cell>> {
    if !table_exists(db, "routing_cells")? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT scope,task_type,engine,model,effort,weight,ok,rework,review_fail,
                token_sum,token_weight,duration_sum,duration_weight,last_at FROM routing_cells",
    )?;
    let rows = statement.query_map([], |r| {
        let last: String = r.get(13)?;
        let factor = epoch(&last).map_or(1.0, |at| decay(at, now));
        Ok(Cell {
            scope: r.get(0)?,
            task_type: r.get(1)?,
            engine: r.get(2)?,
            model: r.get(3)?,
            effort: r.get(4)?,
            weight: r.get::<_, f64>(5)? * factor,
            ok: r.get::<_, f64>(6)? * factor,
            rework: r.get::<_, f64>(7)? * factor,
            review_fail: r.get::<_, f64>(8)? * factor,
            token_sum: r.get::<_, f64>(9)? * factor,
            token_weight: r.get::<_, f64>(10)? * factor,
            duration_sum: r.get::<_, f64>(11)? * factor,
            duration_weight: r.get::<_, f64>(12)? * factor,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// One derived outcome, before it is written.
#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    id: String,
    scope: &'static str,
    task_type: String,
    tier: Option<String>,
    complexity: Option<String>,
    engine: String,
    model: String,
    effort: String,
    source: String,
    outcome: &'static str,
    first_pass: Option<bool>,
    rework: i64,
    review_failures: i64,
    verification_failures: i64,
    escalations: i64,
    duration_ms: Option<i64>,
    prompts: Option<i64>,
    tokens: Option<i64>,
}

/// What one outcome adds to its cell. A cancelled attempt says nothing about the
/// model (the owner or the infrastructure ended it) and contributes nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Contribution {
    weight: f64,
    ok: f64,
    rework: f64,
    review_fail: f64,
    token_sum: f64,
    token_weight: f64,
    duration_sum: f64,
    duration_weight: f64,
}

fn contribution(
    outcome: &str,
    first_pass: Option<bool>,
    rework: i64,
    review_failures: i64,
    tokens: Option<i64>,
    duration_ms: Option<i64>,
) -> Option<Contribution> {
    if outcome == "cancelled" {
        return None;
    }
    Some(Contribution {
        weight: 1.0,
        ok: f64::from(u8::from(outcome == "completed" && first_pass == Some(true))),
        rework: rework as f64,
        review_fail: review_failures as f64,
        token_sum: tokens.map_or(0.0, |t| t as f64),
        token_weight: f64::from(u8::from(tokens.is_some())),
        duration_sum: duration_ms.map_or(0.0, |t| t as f64),
        duration_weight: f64::from(u8::from(duration_ms.is_some())),
    })
}

type Key = (String, String, String, String, String);

/// Add `add` to a cell and take `remove` (an earlier contribution of the same
/// outcome, recorded at `removed_at`) back out of it.
fn apply(
    db: &Connection,
    key: &Key,
    add: Option<Contribution>,
    remove: Option<(Contribution, f64)>,
    at: f64,
    at_text: &str,
) -> CoreResult<()> {
    let stored: Option<(Contribution, String)> = db
        .query_row(
            "SELECT weight,ok,rework,review_fail,token_sum,token_weight,duration_sum,duration_weight,last_at
             FROM routing_cells WHERE scope=?1 AND task_type=?2 AND engine=?3 AND model=?4 AND effort=?5",
            params![key.0, key.1, key.2, key.3, key.4],
            |r| {
                Ok((
                    Contribution {
                        weight: r.get(0)?,
                        ok: r.get(1)?,
                        rework: r.get(2)?,
                        review_fail: r.get(3)?,
                        token_sum: r.get(4)?,
                        token_weight: r.get(5)?,
                        duration_sum: r.get(6)?,
                        duration_weight: r.get(7)?,
                    },
                    r.get(8)?,
                ))
            },
        )
        .optional()?;
    let (mut sums, last_text, last) = match stored {
        Some((sums, last_text)) => {
            let last = epoch(&last_text).unwrap_or(at);
            (sums, last_text, last)
        }
        None => (Contribution::default(), at_text.to_owned(), at),
    };
    // Bring the stored sums forward to the later of the two moments.
    let (now, now_text) = if at >= last {
        (at, at_text.to_owned())
    } else {
        (last, last_text)
    };
    let factor = decay(last, now);
    let scaled = |v: f64| v * factor;
    sums = Contribution {
        weight: scaled(sums.weight),
        ok: scaled(sums.ok),
        rework: scaled(sums.rework),
        review_fail: scaled(sums.review_fail),
        token_sum: scaled(sums.token_sum),
        token_weight: scaled(sums.token_weight),
        duration_sum: scaled(sums.duration_sum),
        duration_weight: scaled(sums.duration_weight),
    };
    if let Some(add) = add {
        sums.weight += add.weight;
        sums.ok += add.ok;
        sums.rework += add.rework;
        sums.review_fail += add.review_fail;
        sums.token_sum += add.token_sum;
        sums.token_weight += add.token_weight;
        sums.duration_sum += add.duration_sum;
        sums.duration_weight += add.duration_weight;
    }
    if let Some((old, old_at)) = remove {
        let f = decay(old_at, now);
        sums.weight -= old.weight * f;
        sums.ok -= old.ok * f;
        sums.rework -= old.rework * f;
        sums.review_fail -= old.review_fail * f;
        sums.token_sum -= old.token_sum * f;
        sums.token_weight -= old.token_weight * f;
        sums.duration_sum -= old.duration_sum * f;
        sums.duration_weight -= old.duration_weight * f;
    }
    let floor = |v: f64| if v < 1e-9 { 0.0 } else { v };
    db.execute(
        "INSERT INTO routing_cells(scope,task_type,engine,model,effort,weight,ok,rework,review_fail,
            token_sum,token_weight,duration_sum,duration_weight,last_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
         ON CONFLICT(scope,task_type,engine,model,effort) DO UPDATE SET
            weight=excluded.weight,ok=excluded.ok,rework=excluded.rework,review_fail=excluded.review_fail,
            token_sum=excluded.token_sum,token_weight=excluded.token_weight,
            duration_sum=excluded.duration_sum,duration_weight=excluded.duration_weight,last_at=excluded.last_at",
        params![
            key.0,
            key.1,
            key.2,
            key.3,
            key.4,
            floor(sums.weight),
            floor(sums.ok),
            floor(sums.rework),
            floor(sums.review_fail),
            floor(sums.token_sum),
            floor(sums.token_weight),
            floor(sums.duration_sum),
            floor(sums.duration_weight),
            now_text
        ],
    )?;
    Ok(())
}

/// Total tokens of one stored `usage_records.tokens_json`, or `None` when the
/// engine reported none. Mirrors the progress totals: a reported `totalTokens`,
/// else the sum of the reported parts.
fn token_total(tokens: &Value) -> Option<i64> {
    if let Some(total) = tokens["totalTokens"].as_i64() {
        return Some(total);
    }
    let parts = [
        "inputTokens",
        "outputTokens",
        "cachedReadTokens",
        "cachedWriteTokens",
    ];
    let known: Vec<i64> = parts.iter().filter_map(|f| tokens[*f].as_i64()).collect();
    if known.is_empty() {
        None
    } else {
        known.into_iter().try_fold(0_i64, i64::checked_add)
    }
}

struct Ev {
    id: i64,
    kind: String,
    payload: Value,
    at: String,
}

fn events(db: &Connection, task: &str) -> CoreResult<Vec<Ev>> {
    let mut statement = db.prepare(
        "SELECT id,type,payload_json,created_at FROM runtime_events
         WHERE task_id=?1 AND type IN ('NATIVE_ROUTE_SELECTED','WORKER_COMPLETED','WORKER_FAILED',
            'ASSIGNMENT_RETRIED','REVIEW_CHANGES_REQUESTED','VERIFICATION_FAILED',
            'NATIVE_COORDINATOR_ROUTE','NATIVE_COORDINATOR_ESCALATED','NATIVE_ATTEMPT_DELIVERY')
         ORDER BY id LIMIT ?2",
    )?;
    let rows = statement.query_map(params![task, MAX_EVENTS], |r| {
        let raw: String = r.get(2)?;
        Ok(Ev {
            id: r.get(0)?,
            kind: r.get(1)?,
            payload: serde_json::from_str(&raw).unwrap_or(Value::Null),
            at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Prompts and reported tokens of the given attempts (all of a task's, or one
/// attempt set), optionally inside a time window `[from, until)`.
fn usage(
    db: &Connection,
    task: &str,
    attempts: &[String],
    window: Option<(&str, Option<&str>)>,
) -> CoreResult<(Option<i64>, Option<i64>)> {
    let mut prompts = 0_i64;
    let mut tokens: Option<i64> = None;
    for attempt in attempts {
        let mut statement = db.prepare(
            "SELECT tokens_json FROM usage_records WHERE task_id=?1 AND attempt_id=?2
               AND (?3 IS NULL OR created_at>=?3) AND (?4 IS NULL OR created_at<?4)",
        )?;
        let (from, until) = window.map_or((None, None), |(f, u)| (Some(f), u));
        let rows = statement.query_map(params![task, attempt, from, until], |r| {
            r.get::<_, String>(0)
        })?;
        for raw in rows {
            prompts += 1;
            let parsed: Value = serde_json::from_str(&raw?).unwrap_or(Value::Null);
            if let Some(total) = token_total(&parsed) {
                tokens = Some(tokens.unwrap_or(0).saturating_add(total));
            }
        }
    }
    Ok((if prompts > 0 { Some(prompts) } else { None }, tokens))
}

fn effort_of(parameters: &Value) -> String {
    ["thought_level", "effort", "reasoning_effort"]
        .iter()
        .find_map(|k| parameters[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("default")
        .to_owned()
}

fn milliseconds(from: &str, to: &str) -> Option<i64> {
    let (a, b) = (epoch(from)?, epoch(to)?);
    if b >= a {
        Some(((b - a) * 1000.0).round() as i64)
    } else {
        None
    }
}

/// A fix node the runtime creates for `node` is named `_fix_<cycle>_<node>`.
fn is_fix_of(fix: &str, node: &str) -> bool {
    fix.strip_prefix("_fix_").is_some_and(|rest| {
        let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        tail.strip_prefix('_') == Some(node) && tail.len() < rest.len()
    })
}

fn infrastructure_failure(db: &Connection, event: i64) -> bool {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM runtime_events f WHERE f.id=?1 AND {})",
        crate::lifecycle::automatic::infrastructure_failure_sql()
    );
    db.query_row(&sql, [event], |r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

fn derive(
    db: &Connection,
    task: &str,
    state: &str,
    terminal_event: i64,
    terminal_at: &str,
) -> CoreResult<Vec<Outcome>> {
    let evs = events(db, task)?;
    let mut out = Vec::new();
    let selections: Vec<&Ev> = evs
        .iter()
        .filter(|e| {
            e.kind == "NATIVE_ROUTE_SELECTED"
                && e.payload["assignment_ref"].is_string()
                && e.payload["engine"].as_str().is_some_and(|s| !s.is_empty())
                && e.payload["model"].as_str().is_some_and(|s| !s.is_empty())
        })
        .collect();
    for (i, route) in selections.iter().enumerate() {
        let assignment = route.payload["assignment_ref"].as_str().unwrap_or_default();
        let node = route.payload["node"].as_str().unwrap_or_default();
        let next = selections
            .iter()
            .skip(i + 1)
            .find(|n| n.payload["assignment_ref"] == route.payload["assignment_ref"])
            .map(|n| n.id);
        let within = |id: i64| id > route.id && next.is_none_or(|n| id < n);
        let finished = evs.iter().find(|e| {
            matches!(e.kind.as_str(), "WORKER_COMPLETED" | "WORKER_FAILED")
                && e.payload["assignment_ref"].as_str() == Some(assignment)
                && within(e.id)
        });
        let outcome = match finished {
            Some(f) if f.kind == "WORKER_COMPLETED" => "completed",
            Some(f) if infrastructure_failure(db, f.id) => "cancelled",
            Some(_) => "failed",
            None if next.is_some() => "escalated_away",
            None => "cancelled",
        };
        let task_type = route.payload["timing_work_kind"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("other")
            .to_owned();
        let scope = if task_type == "review" {
            "review"
        } else {
            "worker"
        };
        let retries = evs
            .iter()
            .filter(|e| {
                e.kind == "ASSIGNMENT_RETRIED"
                    && e.id > route.id
                    && (e.payload["previous_assignment"].as_str() == Some(assignment)
                        || e.payload["assignment_ref"].as_str() == Some(assignment))
            })
            .count() as i64;
        let review_failures = if scope == "worker" && !node.is_empty() {
            evs.iter()
                .filter(|e| {
                    e.kind == "REVIEW_CHANGES_REQUESTED"
                        && e.id > route.id
                        && e.payload["fixes"].as_array().is_some_and(|f| {
                            f.iter()
                                .filter_map(Value::as_str)
                                .any(|f| is_fix_of(f, node))
                        })
                })
                .count() as i64
        } else {
            0
        };
        let attempts: Vec<String> = evs
            .iter()
            .filter(|e| {
                e.kind == "NATIVE_ATTEMPT_DELIVERY"
                    && e.payload["assignment_ref"].as_str() == Some(assignment)
                    && within(e.id)
            })
            .filter_map(|e| e.payload["attempt"].as_str().map(str::to_owned))
            .collect();
        let started = evs.iter().find(|e| {
            e.kind == "NATIVE_ATTEMPT_DELIVERY"
                && e.payload["assignment_ref"].as_str() == Some(assignment)
                && within(e.id)
        });
        let duration_ms = started
            .zip(finished)
            .and_then(|(s, f)| milliseconds(&s.at, &f.at));
        let (prompts, tokens) = usage(db, task, &attempts, None)?;
        let first_pass = match outcome {
            "completed" => Some(retries == 0 && review_failures == 0),
            "cancelled" => None,
            _ => Some(false),
        };
        out.push(Outcome {
            id: format!("{task}:{scope}:{}", route.id),
            scope,
            task_type,
            tier: route.payload["decision"]["role_tier"]
                .as_str()
                .map(str::to_owned),
            complexity: route.payload["timing_complexity"]
                .as_str()
                .map(str::to_owned),
            engine: route.payload["engine"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            model: route.payload["model"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            effort: effort_of(&route.payload["parameters"]),
            source: route.payload["decision"]["basis"]
                .as_str()
                .unwrap_or("auto")
                .to_owned(),
            outcome,
            first_pass,
            rework: retries,
            review_failures,
            verification_failures: 0,
            escalations: i64::from(outcome == "escalated_away"),
            duration_ms,
            prompts,
            tokens,
        });
    }
    out.extend(coordinator_outcomes(
        db,
        task,
        state,
        terminal_event,
        terminal_at,
        &evs,
    )?);
    Ok(out)
}

/// How a coordinator route began, which decides how the previous one ended.
#[derive(Clone, Copy, PartialEq)]
enum Boundary {
    /// A policy or owner pin (`NATIVE_COORDINATOR_ROUTE`).
    Pin,
    /// The runtime judged the running route too weak (effort or model escalation).
    Capability,
    /// The previous route could not run (quota, authentication, an engine
    /// loss): says nothing about how capable it was.
    Availability,
}

struct Segment<'a> {
    id: i64,
    at: &'a str,
    boundary: Boundary,
    /// The policy resolution of a recorded Auto route; `None` for an owner pick
    /// or a legacy switch, which end the previous segment but are not recorded.
    resolution: Option<&'a Value>,
}

/// The coordinator's routed segments, derived from confirmed dispatches and from
/// each segment's own events: a route is recorded only when a coordinator
/// delivery happened under it, and the verification and review failures between
/// its pin and the next route change belong to it alone. A segment the runtime
/// moved away from because the route was too weak is a capability failure; one
/// that ended by an availability or infrastructure switch, an owner choice or the
/// task being stopped says nothing about the model and contributes nothing. A
/// replacement that finishes its own segment without rework is a first-pass
/// success whatever happened to the route before it.
fn coordinator_outcomes(
    db: &Connection,
    task: &str,
    state: &str,
    terminal_event: i64,
    terminal_at: &str,
    evs: &[Ev],
) -> CoreResult<Vec<Outcome>> {
    let mut segments: Vec<Segment> = Vec::new();
    for e in evs {
        let (boundary, resolution) = match e.kind.as_str() {
            "NATIVE_COORDINATOR_ROUTE" => (Boundary::Pin, &e.payload["resolution"]),
            "NATIVE_COORDINATOR_ESCALATED" => {
                let capability = e.payload["auto"] == true
                    && matches!(e.payload["kind"].as_str(), Some("effort" | "model"));
                (
                    if capability {
                        Boundary::Capability
                    } else {
                        Boundary::Availability
                    },
                    &e.payload["pin"]["resolution"],
                )
            }
            _ => continue,
        };
        segments.push(Segment {
            id: e.id,
            at: &e.at,
            boundary,
            resolution: resolution["selection"].is_object().then_some(resolution),
        });
    }
    // A failure of the infrastructure (a verifier environment, a lost engine)
    // is not evidence about the route that happened to be running.
    let terminal_infrastructure = state == "FAILED" && infrastructure_failure(db, terminal_event);
    let mut out = Vec::new();
    for (i, segment) in segments.iter().enumerate() {
        let Some(resolution) = segment.resolution else {
            continue;
        };
        let next = segments.get(i + 1);
        let within = |id: i64| id >= segment.id && next.is_none_or(|n| id < n.id);
        let deliveries: Vec<&Ev> = evs
            .iter()
            .filter(|e| {
                e.kind == "NATIVE_ATTEMPT_DELIVERY"
                    && e.payload["role"].as_str() == Some("coordinator")
                    && within(e.id)
            })
            .collect();
        // Never dispatched under this route (a provisional pin, an escalation
        // recorded just before the task ended): nothing was observed.
        let Some(first) = deliveries.first() else {
            continue;
        };
        let attempts: Vec<String> = deliveries
            .iter()
            .filter_map(|e| e.payload["attempt"].as_str().map(str::to_owned))
            .collect();
        let until: &str = next.map_or(terminal_at, |n| n.at);
        let vf = evs
            .iter()
            .filter(|e| {
                e.kind == "VERIFICATION_FAILED" && within(e.id) && !infrastructure_failure(db, e.id)
            })
            .count() as i64;
        let rf = evs
            .iter()
            .filter(|e| e.kind == "REVIEW_CHANGES_REQUESTED" && within(e.id))
            .count() as i64;
        let (outcome, escalations) = match next {
            Some(n) if n.boundary == Boundary::Capability => ("escalated_away", 1),
            Some(_) => ("cancelled", 0),
            None => match state {
                "COMPLETED" => ("completed", 0),
                "FAILED" if !terminal_infrastructure => ("failed", 0),
                _ => ("cancelled", 0),
            },
        };
        let first_pass = match outcome {
            "completed" => Some(vf == 0 && rf == 0),
            "cancelled" => None,
            _ => Some(false),
        };
        let selection = &resolution["selection"];
        let id = segment.id;
        let (prompts, tokens) = usage(db, task, &attempts, Some((first.at.as_str(), Some(until))))?;
        out.push(Outcome {
            id: format!("{task}:coordinator:{id}"),
            scope: "coordinator",
            task_type: resolution["classification"]["intent"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("other")
                .to_owned(),
            tier: resolution["difficulty"]["tier"].as_str().map(str::to_owned),
            complexity: None,
            engine: selection["engine"].as_str().unwrap_or_default().to_owned(),
            model: selection["model"].as_str().unwrap_or_default().to_owned(),
            effort: selection["effort"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("default")
                .to_owned(),
            source: resolution["source"].as_str().unwrap_or("auto").to_owned(),
            outcome,
            first_pass,
            rework: 0,
            review_failures: rf,
            verification_failures: vf,
            escalations,
            duration_ms: milliseconds(&first.at, until),
            prompts,
            tokens,
        });
    }
    out.retain(|o| !o.engine.is_empty() && !o.model.is_empty());
    Ok(out)
}

/// Record the routing outcomes of a task that just reached `state` (`COMPLETED`,
/// `FAILED` or `CANCELLED`) through the event `event_id`. Idempotent: a task
/// recorded again replaces its earlier rows and corrects the cells by the
/// difference. Returns the number of outcome rows written.
pub fn record_task_tx(
    db: &Connection,
    task: &str,
    state: &str,
    event_id: i64,
) -> CoreResult<usize> {
    if !table_exists(db, "routing_outcomes")? || !table_exists(db, "routing_cells")? {
        return Ok(0);
    }
    let terminal_at: String = db.query_row(
        "SELECT created_at FROM runtime_events WHERE id=?",
        [event_id],
        |r| r.get(0),
    )?;
    let at = epoch(&terminal_at).unwrap_or_else(now_epoch);
    let outcomes = derive(db, task, state, event_id, &terminal_at)?;
    for o in &outcomes {
        let old: Option<(Key, Option<Contribution>, f64)> = db
            .query_row(
                "SELECT scope,task_type,engine,model,effort,outcome,first_pass,rework_count,review_failures,
                        tokens_total,duration_ms,recorded_at FROM routing_outcomes WHERE id=?",
                [&o.id],
                |r| {
                    let key: Key = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
                    let outcome: String = r.get(5)?;
                    let first_pass: Option<i64> = r.get(6)?;
                    let recorded: String = r.get(11)?;
                    Ok((
                        key,
                        contribution(
                            &outcome,
                            first_pass.map(|v| v == 1),
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                        ),
                        epoch(&recorded).unwrap_or(at),
                    ))
                },
            )
            .optional()?;
        let key: Key = (
            o.scope.to_owned(),
            o.task_type.clone(),
            o.engine.clone(),
            o.model.clone(),
            o.effort.clone(),
        );
        let new = contribution(
            o.outcome,
            o.first_pass,
            o.rework,
            o.review_failures,
            o.tokens,
            o.duration_ms,
        );
        match old {
            Some((old_key, old_contribution, old_at)) if old_key != key => {
                if let Some(c) = old_contribution {
                    apply(db, &old_key, None, Some((c, old_at)), at, &terminal_at)?;
                }
                apply(db, &key, new, None, at, &terminal_at)?;
            }
            Some((_, old_contribution, old_at)) => {
                apply(
                    db,
                    &key,
                    new,
                    old_contribution.map(|c| (c, old_at)),
                    at,
                    &terminal_at,
                )?;
            }
            None => apply(db, &key, new, None, at, &terminal_at)?,
        }
        db.execute(
            "INSERT INTO routing_outcomes(id,task_id,scope,task_type,tier,complexity,engine,model,effort,source,
                outcome,first_pass,rework_count,review_failures,verification_failures,escalations,
                duration_ms,prompts,tokens_total,recorded_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
             ON CONFLICT(id) DO UPDATE SET task_type=excluded.task_type,tier=excluded.tier,
                complexity=excluded.complexity,engine=excluded.engine,model=excluded.model,
                effort=excluded.effort,source=excluded.source,outcome=excluded.outcome,
                first_pass=excluded.first_pass,rework_count=excluded.rework_count,
                review_failures=excluded.review_failures,
                verification_failures=excluded.verification_failures,escalations=excluded.escalations,
                duration_ms=excluded.duration_ms,prompts=excluded.prompts,
                tokens_total=excluded.tokens_total,recorded_at=excluded.recorded_at",
            params![
                o.id,
                task,
                o.scope,
                o.task_type,
                o.tier,
                o.complexity,
                o.engine,
                o.model,
                o.effort,
                o.source,
                o.outcome,
                o.first_pass.map(i64::from),
                o.rework,
                o.review_failures,
                o.verification_failures,
                o.escalations,
                o.duration_ms,
                o.prompts,
                o.tokens,
                terminal_at
            ],
        )?;
    }
    Ok(outcomes.len())
}

/// [`record_task_tx`] that can never fail its caller: it runs inside its own
/// savepoint, so an error rolls back only the history rows and the surrounding
/// state change commits as it would have without this module.
pub(crate) fn record_best_effort(db: &Connection, task: &str, state: &str, event_id: i64) {
    if db.execute_batch("SAVEPOINT routing_history").is_err() {
        return;
    }
    let settled = match record_task_tx(db, task, state, event_id) {
        Ok(_) => db.execute_batch("RELEASE routing_history"),
        Err(_) => db
            .execute_batch("ROLLBACK TO routing_history")
            .and_then(|()| db.execute_batch("RELEASE routing_history")),
    };
    let _ = settled;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lifecycle, OpenMode, ProjectKey, Store, StoreChannel};
    use serde_json::json;

    fn store() -> (Store, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("routing-history-{}", uuid::Uuid::new_v4()));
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

    fn route(
        db: &Connection,
        assignment: &str,
        node: &str,
        kind: &str,
        model: &str,
        effort: &str,
    ) -> i64 {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_ROUTE_SELECTED",
            json!({"assignment_ref":assignment,"node":node,"revision":1,"timing_work_kind":kind,
                "timing_complexity":"normal","engine":"codex-acp","model":model,
                "parameters":{"thought_level":effort},"decision":{"role_tier":"standard","basis":"auto"}}),
        )
        .unwrap()
    }

    fn deliver(db: &Connection, assignment: &str, attempt: &str, route_event: i64) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_ATTEMPT_DELIVERY",
            json!({"assignment_ref":assignment,"attempt":attempt,"first":true,"route_event":route_event}),
        )
        .unwrap();
    }

    fn finish(db: &Connection, kind: &str, assignment: &str, attempt: &str) {
        lifecycle::event_tx(
            db,
            "t",
            kind,
            json!({"assignment_ref":assignment,"attempt_id":attempt,"result":{}}),
        )
        .unwrap();
    }

    fn usage_row(db: &Connection, id: &str, attempt: &str, tokens: Value) {
        db.execute(
            "INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,failed,created_at)
             VALUES (?,?,?,?,1,'engine_reported',?,0,?)",
            params![id, "t", attempt, "s", tokens.to_string(), crate::now()],
        )
        .unwrap();
    }

    /// A coordinator route pin carrying a policy resolution.
    fn pin(db: &Connection, route: &str, model: &str, effort: &str) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COORDINATOR_ROUTE",
            json!({"route_id":route,"resolution":{"source":"auto",
                "selection":{"engine":"codex-acp","model":model,"effort":effort},
                "classification":{"intent":"debugging"},"difficulty":{"tier":"standard"}}}),
        )
        .unwrap();
    }

    /// A runtime route change of an Auto task (`kind`: effort, model or availability).
    fn switch(db: &Connection, kind: &str, model: &str, effort: &str) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COORDINATOR_ESCALATED",
            json!({"auto":true,"kind":kind,"pin":{"route_id":"xr_n","resolution":{"source":"escalation",
                "selection":{"engine":"codex-acp","model":model,"effort":effort},
                "classification":{"intent":"debugging"},"difficulty":{"tier":"deep"}}}}),
        )
        .unwrap();
    }

    /// A confirmed coordinator dispatch under the latest route.
    fn dispatch(db: &Connection, attempt: &str) {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_ATTEMPT_DELIVERY",
            json!({"attempt":attempt,"assignment_ref":null,"role":"coordinator","first":true}),
        )
        .unwrap();
    }

    fn fail_verification(db: &Connection) {
        lifecycle::event_tx(db, "t", "VERIFICATION_FAILED", json!({"check":"build"})).unwrap();
    }

    fn coordinator_cells(store: &Store) -> Vec<Cell> {
        store
            .read(|db| cells(db, now_epoch()))
            .unwrap()
            .into_iter()
            .filter(|c| c.scope == "coordinator")
            .collect()
    }

    fn cell<'a>(
        cells: &'a [Cell],
        scope: &str,
        task_type: &str,
        model: &str,
        effort: &str,
    ) -> Option<&'a Cell> {
        cells.iter().find(|c| {
            c.scope == scope && c.task_type == task_type && c.model == model && c.effort == effort
        })
    }

    #[test]
    fn outcomes_are_derived_from_events_and_recording_is_idempotent() {
        let (store, root) = store();
        store
            .write(|db| {
                // Coordinator: a provisional pin, then the final one (the latest wins).
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ROUTE", json!({"route_id":"xr_a",
                    "resolution":{"source":"auto_provisional","selection":{"engine":"codex-acp","model":"luna","effort":"low"},
                        "classification":{"intent":"debugging"},"difficulty":{"tier":"standard"}}}))?;
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ROUTE", json!({"route_id":"xr_b",
                    "resolution":{"source":"auto","selection":{"engine":"codex-acp","model":"sol","effort":"high"},
                        "classification":{"intent":"debugging"},"difficulty":{"tier":"deep"}}}))?;
                dispatch(db, "co1");
                // Worker one finishes on the first pass; worker two needs a review fix.
                let r1 = route(db, "a1", "n1", "implementation", "sol", "medium");
                deliver(db, "a1", "at1", r1);
                usage_row(db, "u1", "at1", json!({"totalTokens": 1000}));
                usage_row(db, "u2", "at1", json!({"inputTokens": 200, "outputTokens": 50}));
                finish(db, "WORKER_COMPLETED", "a1", "at1");
                let r2 = route(db, "a2", "n2", "implementation", "sol", "medium");
                deliver(db, "a2", "at2", r2);
                finish(db, "WORKER_COMPLETED", "a2", "at2");
                lifecycle::event_tx(db, "t", "REVIEW_CHANGES_REQUESTED",
                    json!({"review":"rv","fixes":["_fix_1_n2"],"targeted":true}))?;
                // A reviewer that completed, and a worker the owner stopped (no result).
                let r3 = route(db, "a3", "n3", "review", "sol", "high");
                deliver(db, "a3", "at3", r3);
                finish(db, "WORKER_COMPLETED", "a3", "at3");
                route(db, "a4", "n4", "implementation", "sol", "medium");
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
                assert_eq!(record_task_tx(db, "t", "COMPLETED", end)?, 5);
                Ok(())
            })
            .unwrap();
        let read = |now| store.read(|db| cells(db, now)).unwrap();
        let at = now_epoch();
        let first = read(at);
        // Two implementation outcomes in one cell: one first-pass success, one with a review failure.
        let implementation = cell(&first, "worker", "implementation", "sol", "medium").unwrap();
        assert!(
            (implementation.weight - 2.0).abs() < 1e-6,
            "{implementation:?}"
        );
        assert!((implementation.ok - 1.0).abs() < 1e-6);
        assert!((implementation.review_fail - 1.0).abs() < 1e-6);
        // Tokens are known for one of them only; the unknown one is not counted as zero.
        assert!(
            (implementation.token_sum - 1250.0).abs() < 1e-3,
            "{implementation:?}"
        );
        assert!((implementation.token_weight - 1.0).abs() < 1e-6);
        // The owner-stopped worker contributed nothing.
        let review = cell(&first, "review", "review", "sol", "high").unwrap();
        assert!((review.weight - 1.0).abs() < 1e-6 && (review.ok - 1.0).abs() < 1e-6);
        let coordinator = cell(&first, "coordinator", "debugging", "sol", "high").unwrap();
        assert!((coordinator.weight - 1.0).abs() < 1e-6);
        assert!(
            coordinator.ok.abs() < 1e-6,
            "a review failure means no first pass"
        );
        assert!(cell(&first, "coordinator", "debugging", "luna", "low").is_none());
        let rows: i64 = store
            .read(|db| Ok(db.query_row("SELECT count(*) FROM routing_outcomes", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(rows, 5);
        let cancelled: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM routing_outcomes WHERE outcome='cancelled' AND first_pass IS NULL",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(cancelled, 1);
        // Recording the same task again changes nothing.
        store
            .write(|db| {
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
                record_task_tx(db, "t", "COMPLETED", end)?;
                Ok(())
            })
            .unwrap();
        let again = read(at);
        for (a, b) in first.iter().zip(again.iter()) {
            assert!(
                (a.weight - b.weight).abs() < 1e-3 && (a.ok - b.ok).abs() < 1e-3,
                "{a:?} {b:?}"
            );
        }
        // Observations fade: a reading a half-life later sees half the weight.
        let later = read(at + HALF_LIFE_DAYS * DAY);
        let faded = cell(&later, "worker", "implementation", "sol", "medium").unwrap();
        assert!((faded.weight - 1.0).abs() < 0.01, "{faded:?}");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_reopened_task_that_ends_differently_replaces_its_contribution() {
        let (store, root) = store();
        store
            .write(|db| {
                let r = route(db, "a1", "n1", "debugging", "sol", "high");
                deliver(db, "a1", "at1", r);
                finish(db, "WORKER_COMPLETED", "a1", "at1");
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
                record_task_tx(db, "t", "COMPLETED", end)?;
                Ok(())
            })
            .unwrap();
        let weight = |db: &Connection| {
            cells(db, now_epoch())
                .unwrap()
                .iter()
                .find(|c| c.task_type == "debugging")
                .map(|c| (c.weight, c.ok))
                .unwrap()
        };
        let (w, ok) = store.read(|db| Ok(weight(db))).unwrap();
        assert!((w - 1.0).abs() < 1e-3 && (ok - 1.0).abs() < 1e-3);
        // The task is reopened, a review then asks for a fix of that node, and it ends again.
        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_CHANGES_REQUESTED",
                    json!({"review":"rv","fixes":["_fix_1_n1"],"targeted":true}),
                )?;
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
                record_task_tx(db, "t", "COMPLETED", end)?;
                Ok(())
            })
            .unwrap();
        let (w, ok) = store.read(|db| Ok(weight(db))).unwrap();
        assert!((w - 1.0).abs() < 1e-3, "one outcome, not two: {w}");
        assert!(ok.abs() < 1e-3, "no longer a first-pass success: {ok}");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_terminal_state_change_records_without_failing_and_retention_keeps_cells() {
        let (store, root) = store();
        store
            .write(|db| {
                let r = route(db, "a1", "n1", "implementation", "sol", "medium");
                deliver(db, "a1", "at1", r);
                finish(db, "WORKER_COMPLETED", "a1", "at1");
                // The hook in `event_tx` records on the terminal transition.
                lifecycle::event_tx(
                    db,
                    "t",
                    "TASK_STATE_CHANGED",
                    json!({"previous":"EXECUTING","state":"FAILED"}),
                )?;
                Ok(())
            })
            .unwrap();
        let count = |table: &str| -> i64 {
            store
                .read(|db| {
                    Ok(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
                })
                .unwrap()
        };
        assert_eq!(count("routing_outcomes"), 1);
        assert_eq!(count("routing_cells"), 1);
        // A store without the group is read as empty history, and recording is a no-op.
        store
            .write(|db| {
                db.execute_batch("DROP TABLE routing_cells; DROP TABLE routing_outcomes;")?;
                assert!(cells(db, now_epoch())?.is_empty());
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
                assert_eq!(record_task_tx(db, "t", "COMPLETED", end)?, 0);
                lifecycle::event_tx(
                    db,
                    "t",
                    "TASK_STATE_CHANGED",
                    json!({"previous":"FAILED","state":"CANCELLED"}),
                )?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    fn settle(store: &Store, state: &str, terminal: Value) {
        store
            .write(|db| {
                let end = lifecycle::event_tx(db, "t", "TASK_PROGRESS", terminal)?;
                record_task_tx(db, "t", state, end)?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_replacement_that_finishes_its_own_segment_is_a_first_pass_success() {
        let (store, root) = store();
        store
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                // The first route fails a verification and is judged too weak.
                fail_verification(db);
                switch(db, "model", "sol", "high");
                dispatch(db, "co2");
                Ok(())
            })
            .unwrap();
        settle(&store, "COMPLETED", json!({}));
        let cells = coordinator_cells(&store);
        let weak = cell(&cells, "coordinator", "debugging", "luna", "low").unwrap();
        assert!(
            (weak.weight - 1.0).abs() < 1e-6 && weak.ok.abs() < 1e-6,
            "{weak:?}"
        );
        let replacement = cell(&cells, "coordinator", "debugging", "sol", "high").unwrap();
        assert!((replacement.weight - 1.0).abs() < 1e-6, "{replacement:?}");
        assert!(
            (replacement.ok - 1.0).abs() < 1e-6,
            "no rework of its own: {replacement:?}"
        );
        assert!(replacement.review_fail.abs() < 1e-6);
        let escalations: Vec<(String, i64)> = store
            .read(|db| {
                let mut s = db.prepare(
                    "SELECT model,escalations FROM routing_outcomes WHERE scope='coordinator' ORDER BY model",
                )?;
                let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(
            escalations,
            vec![("luna".to_owned(), 1), ("sol".to_owned(), 0)]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_failure_after_the_switch_belongs_to_the_replacement_alone() {
        let (store, root) = store();
        store
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                switch(db, "effort", "luna", "high");
                dispatch(db, "co2");
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_CHANGES_REQUESTED",
                    json!({"review":"rv","fixes":["_fix_1_n"],"targeted":true}),
                )?;
                Ok(())
            })
            .unwrap();
        settle(&store, "COMPLETED", json!({}));
        let cells = coordinator_cells(&store);
        // The earlier route handed over before any review: judged by its escalation only.
        let first = cell(&cells, "coordinator", "debugging", "luna", "low").unwrap();
        assert!(
            first.review_fail.abs() < 1e-6 && first.ok.abs() < 1e-6,
            "{first:?}"
        );
        let second = cell(&cells, "coordinator", "debugging", "luna", "high").unwrap();
        assert!(
            (second.review_fail - 1.0).abs() < 1e-6 && second.ok.abs() < 1e-6,
            "{second:?}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn availability_switches_say_nothing_about_either_capability() {
        let (store, root) = store();
        store
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                // The move itself (quota exhausted) is no verdict on either route.
                switch(db, "availability", "sol", "high");
                dispatch(db, "co2");
                // A legacy provider switch without a policy resolution, then a third run.
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_COORDINATOR_ESCALATED",
                    json!({"pin":{"route_id":"xr_x"},"reason":"authentication"}),
                )?;
                dispatch(db, "co3");
                Ok(())
            })
            .unwrap();
        settle(&store, "COMPLETED", json!({}));
        let cells = coordinator_cells(&store);
        assert!(
            cells.iter().all(|c| c.weight.abs() < 1e-6),
            "no observation: {cells:?}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn external_failures_and_undispatched_routes_are_not_capability_evidence() {
        let (store, root) = store();
        store
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                // An escalation recorded, but no turn ever ran on it.
                switch(db, "model", "sol", "high");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fail_task(&store, "native_session_start_failed").as_deref(),
            Some("engine_failure")
        );
        let cells = coordinator_cells(&store);
        let weak = cell(&cells, "coordinator", "debugging", "luna", "low").unwrap();
        assert!(
            (weak.weight - 1.0).abs() < 1e-6,
            "escalated away is a capability verdict: {weak:?}"
        );
        assert!(
            cell(&cells, "coordinator", "debugging", "sol", "high")
                .is_none_or(|c| c.weight.abs() < 1e-6),
            "never dispatched"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);

        // The same task ending on an infrastructure failure of the only route counts for
        // nothing. The task really reaches FAILED through the lifecycle transition, whose
        // terminal event carries the class the runtime derived from its blocker.
        let (second, second_root) = self::tests::store();
        second
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fail_task(&second, "native_session_start_failed").as_deref(),
            Some("engine_failure")
        );
        let cells = coordinator_cells(&second);
        assert!(
            cells.iter().all(|c| c.weight.abs() < 1e-6),
            "no observation: {cells:?}"
        );
        drop(second);
        let _ = std::fs::remove_dir_all(second_root);

        // An ordinary failure of the same route is a failure of the route: the real
        // terminal transition of an uncertified answer carries no infrastructure class.
        let (third, third_root) = self::tests::store();
        third
            .write(|db| {
                pin(db, "xr_a", "luna", "low");
                dispatch(db, "co1");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fail_task(&third, "answer_not_certified:completion_review_missing"),
            None
        );
        let cells = coordinator_cells(&third);
        let failed = cell(&cells, "coordinator", "debugging", "luna", "low").unwrap();
        assert!(
            (failed.weight - 1.0).abs() < 1e-6 && failed.ok.abs() < 1e-6,
            "{failed:?}"
        );
        drop(third);
        let _ = std::fs::remove_dir_all(third_root);
    }

    /// Drive the task to FAILED through the real lifecycle transition and return the
    /// `failure_class` its terminal event carries.
    fn fail_task(store: &Store, blocker: &str) -> Option<String> {
        store
            .write(|db| {
                lifecycle::domain::state_tx(db, "t", crate::TaskState::Failed, Some(blocker))?;
                Ok(())
            })
            .unwrap();
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT json_extract(payload_json,'$.failure_class') FROM runtime_events
                     WHERE task_id='t' AND type='TASK_STATE_CHANGED' ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get::<_, Option<String>>(0),
                )?)
            })
            .unwrap()
    }

    #[test]
    fn the_real_failed_transition_classifies_from_retained_failure_evidence() {
        // Every worker failure of the attempt is the infrastructure's (a lost worker):
        // the failed end is not the route's.
        let (lost, lost_root) = self::tests::store();
        lost.write(|db| {
            pin(db, "xr_a", "luna", "low");
            dispatch(db, "co1");
            lifecycle::event_tx(
                db,
                "t",
                "WORKER_FAILED",
                json!({"assignment_ref":"a1","failure_class":"worker_lost","result":{}}),
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fail_task(&lost, "worker_failed").as_deref(),
            Some("sandbox_unavailable")
        );
        let cells = coordinator_cells(&lost);
        assert!(
            cells.iter().all(|c| c.weight.abs() < 1e-6),
            "no observation: {cells:?}"
        );
        drop(lost);
        let _ = std::fs::remove_dir_all(lost_root);

        // Neighbor: a worker that failed on its own work leaves the failed end a capability
        // failure of the route.
        let (own, own_root) = self::tests::store();
        own.write(|db| {
            pin(db, "xr_a", "luna", "low");
            dispatch(db, "co1");
            lifecycle::event_tx(
                db,
                "t",
                "WORKER_FAILED",
                json!({"assignment_ref":"a1","result":{"blocker":{"kind":"other"}}}),
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fail_task(&own, "worker_failed"), None);
        let cells = coordinator_cells(&own);
        let failed = cell(&cells, "coordinator", "debugging", "luna", "low").unwrap();
        assert!(
            (failed.weight - 1.0).abs() < 1e-6 && failed.ok.abs() < 1e-6,
            "{failed:?}"
        );
        drop(own);
        let _ = std::fs::remove_dir_all(own_root);

        // A blocker that is no infrastructure stop, and one that is not a failure at all,
        // never carry a class.
        let (blank, blank_root) = self::tests::store();
        assert_eq!(fail_task(&blank, "  "), None);
        drop(blank);
        let _ = std::fs::remove_dir_all(blank_root);
    }

    #[test]
    fn decay_halves_every_half_life() {
        let day = DAY;
        assert!((decay(0.0, HALF_LIFE_DAYS * day) - 0.5).abs() < 1e-12);
        assert!((decay(0.0, 2.0 * HALF_LIFE_DAYS * day) - 0.25).abs() < 1e-12);
        assert_eq!(decay(10.0, 5.0), 1.0, "time never runs backwards");
    }

    #[test]
    fn fix_nodes_are_matched_exactly() {
        assert!(is_fix_of("_fix_1_build", "build"));
        assert!(is_fix_of("_fix_12_build", "build"));
        assert!(!is_fix_of("_fix_1_rebuild", "build"));
        assert!(!is_fix_of("_fix__build", "build"));
        assert!(!is_fix_of("build", "build"));
    }

    #[test]
    fn token_totals_prefer_the_reported_total() {
        assert_eq!(
            token_total(&serde_json::json!({"totalTokens": 40, "inputTokens": 1})),
            Some(40)
        );
        assert_eq!(
            token_total(&serde_json::json!({"inputTokens": 10, "outputTokens": 5})),
            Some(15)
        );
        assert_eq!(token_total(&serde_json::json!({})), None);
    }

    #[test]
    fn a_cancelled_attempt_contributes_nothing() {
        assert_eq!(
            contribution("cancelled", None, 0, 0, Some(5), Some(5)),
            None
        );
        let c = contribution("completed", Some(true), 0, 0, None, Some(1200)).unwrap();
        assert_eq!(
            (c.weight, c.ok, c.token_weight, c.duration_weight),
            (1.0, 1.0, 0.0, 1.0)
        );
        let c = contribution("completed", Some(false), 2, 1, Some(9), None).unwrap();
        assert_eq!(
            (c.ok, c.rework, c.review_fail, c.token_sum),
            (0.0, 2.0, 1.0, 9.0)
        );
        assert_eq!(
            contribution("failed", Some(false), 0, 0, None, None)
                .unwrap()
                .ok,
            0.0
        );
    }
}

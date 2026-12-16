//! Reconciled lost-worker retries. Python: orchestration/recovery.py:110-252;
//! engine/retry_policy.py:134-155. No prompt/process action runs in this module.
pub use crate::lifecycle::transition::worker_retry::action_outcome_known;
use crate::{
    error::refuse,
    lifecycle::{domain, effects, event_tx, transition::worker_retry::retry_basis, waits},
    ports::ProcessObservation,
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
/// Why an attempt ended, when it is not the model's failure: the engine, the
/// transport, the session vanishing without the model ending its turn, a lost
/// login, no capacity, the owner pausing, the runtime restarting, the sandbox not
/// being prepared, or the verifier's environment. A retry after one of these never
/// escalates the node, never takes a ladder rung and never replans.
pub const INFRASTRUCTURE_CLASSES: [&str; 9] = [
    "engine_failure",
    "transport_failure",
    "worker_lost",
    "authorization_loss",
    "capacity_unavailable",
    "owner_paused",
    "runtime_restart",
    "sandbox_unavailable",
    "verifier_environment",
];
/// Whether a recorded failure class is infrastructure (see [`INFRASTRUCTURE_CLASSES`]).
/// Every other class (`result_refused`, `degenerate_turn`, `indeterminate`, ...) is
/// the attempt's own quality and may escalate its node.
pub fn infrastructure_class(class: &str) -> bool {
    INFRASTRUCTURE_CLASSES.contains(&class)
}
/// Infrastructure retries of one node lineage (the node and its review fixes, in
/// every plan revision since the task was last reopened) that run on the ordinary
/// backoff. After this many the node keeps waiting on a long, growing delay
/// ([`INFRASTRUCTURE_WAIT_FIRST`]) instead of stopping: no rung, no replan.
pub const INFRASTRUCTURE_RETRY_CAP: usize = 6;
/// The first delay of an exhausted lineage's infrastructure wait, in seconds; it
/// doubles with every further loss up to [`INFRASTRUCTURE_WAIT_MAX`].
pub const INFRASTRUCTURE_WAIT_FIRST: f64 = 300.0;
pub const INFRASTRUCTURE_WAIT_MAX: f64 = 3600.0;
/// Ordinary (non-route, non-infrastructure) retries of one node per plan revision;
/// the next ordinary loss stops with `worker_retry_limit`.
pub const ORDINARY_RETRY_CAP: usize = 2;

/// Whether a recorded `ASSIGNMENT_RETRIED` payload counts toward
/// [`ORDINARY_RETRY_CAP`].
fn ordinary_retry(r: &Value) -> bool {
    r["route_failure"] != true
        && r["failed_at"].is_null()
        && r["auth_retry"] != true
        && r["owner_wait_continuation"] != true
        && r["obstacle_retry"] != true
        && r["reason"] != "dependency_checkpoint"
}

/// Ordinary retries of `node` already used in plan `revision` (the count
/// [`retry_lost_tx`] compares with [`ORDINARY_RETRY_CAP`]).
pub fn ordinary_retries_used(
    db: &Connection,
    task: &str,
    node: &str,
    revision: i64,
) -> CoreResult<usize> {
    let rows = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?",
        )?
        .query_map((task, node, revision), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut used = 0;
    for row in rows {
        if ordinary_retry(&serde_json::from_str::<Value>(&row)?) {
            used += 1;
        }
    }
    Ok(used)
}

/// The owner's pause belongs to this worker only between its authenticated
/// session configuration (or first delivery) and its recorded ending.
pub fn owner_pause_during_attempt(
    db: &Connection,
    task: &str,
    attempt: &str,
) -> CoreResult<Option<i64>> {
    Ok(db.query_row(
        "WITH worker AS (SELECT channel_id,assignment_id FROM trusted_channels
            WHERE task_id=?1 AND role='worker' AND attempt_id=?2),
         started AS (SELECT min(id) AS id FROM runtime_events e WHERE task_id=?1 AND actor='runtime'
             AND type IN ('NATIVE_ATTEMPT_DELIVERY','NATIVE_SESSION_CONFIGURED')
             AND ((type='NATIVE_ATTEMPT_DELIVERY' AND json_extract(payload_json,'$.attempt')=?2)
               OR (type='NATIVE_SESSION_CONFIGURED' AND EXISTS(SELECT 1 FROM worker w
                  WHERE w.channel_id=json_extract(e.payload_json,'$.channel_id')
                    AND w.assignment_id=json_extract(e.payload_json,'$.assignment'))))),
         ended AS (SELECT min(id) AS id FROM runtime_events e WHERE task_id=?1 AND actor='runtime'
             AND type='ATTEMPT_ENDED' AND json_extract(payload_json,'$.attempt')=?2)
         SELECT min(p.id) FROM runtime_events p, started, ended
         WHERE p.task_id=?1 AND p.actor='runtime' AND p.type='OWNER_TASK_PAUSED'
           AND coalesce(json_extract(p.payload_json,'$.initiator'),'owner')='owner'
           AND p.id>started.id AND (ended.id IS NULL OR p.id<ended.id)",
        (task, attempt), |row| row.get(0),
    )?)
}

/// Read older service endings against their ordered journal evidence. Keep
/// the historical events immutable and bind the corrected handoff to both ids.
pub(crate) fn interrupted_by_owner(
    db: &Connection, task: &str, assignment: &str, attempt: &str,
) -> CoreResult<Option<Value>> {
    let ending: Option<i64> = db.query_row(
        "SELECT id FROM runtime_events WHERE task_id=? AND type='ATTEMPT_ENDED' AND actor='runtime'
           AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.attempt')=?
           AND json_extract(payload_json,'$.cause')='native_task_interrupted'
           AND json_extract(payload_json,'$.failure_class')='runtime_restart' ORDER BY id LIMIT 1",
        (task, assignment, attempt), |row| row.get(0),
    ).optional()?;
    let Some(ending) = ending else { return Ok(None) };
    Ok(owner_pause_during_attempt(db, task, attempt)?.map(|pause|
        json!({"attempt_ended_event":ending,"owner_pause_event":pause})))
}

pub(crate) fn apply_owner_pause(failure: &mut Value, evidence: Value) {
    failure["failure_class"] = json!("owner_paused");
    if !failure["ending"].is_object() {
        let recorded = failure["ending"].take();
        failure["ending"] = json!({"recorded":recorded});
    }
    failure["ending"]["origin"] = json!("owner");
    failure["ending"]["owner_paused"] = json!(true);
    failure["ending"]["pause_attribution"] = evidence;
}

/// Classes that are not a failure of the node at all (the owner paused, the runtime
/// restarted): retried at once and never counted toward [`INFRASTRUCTURE_RETRY_CAP`].
/// A restart streak has its own bound, [`RESTART_RETRY_CAP`].
fn interruption(class: &str) -> bool {
    matches!(class, "owner_paused" | "runtime_restart")
}
/// Restart-caused retries of one node lineage, counted since the task last made
/// progress (`TASK_PROGRESS`), was reopened or the owner asked for a retry, that run
/// at once. The next one waits ([`infrastructure_wait`]) before handoff: a service
/// that keeps dying under the same node would otherwise restart it cold forever.
pub const RESTART_RETRY_CAP: usize = 3;
/// Dedup-key prefix of the owner question a persistent infrastructure failure of a
/// worker node raises.
pub const INFRASTRUCTURE_QUESTION_PREFIX: &str = "runtime:infra:";
/// The fixed options of that question, in order: what the runtime does for each is
/// decided by the runtime, never by wording (`retry_now` lifts the node's hold,
/// `pause` is the owner pause the card's `after` carries, `close_as_is` is the
/// owner's uncertified close).
pub const INFRASTRUCTURE_QUESTION_OPTIONS: [&str; 3] = ["retry_now", "pause", "close_as_is"];
/// The runtime's record that a node waiting for engine capacity keeps waiting: never
/// an owner question.
pub const CAPACITY_WAIT_DECIDED: &str = "CAPACITY_WAIT_DECIDED_BY_RUNTIME";

/// Restart-caused retries of `node`'s lineage since the last progress, reopen or
/// owner retry request.
pub fn restart_retries_without_progress(
    db: &Connection,
    task: &str,
    node: &str,
) -> CoreResult<usize> {
    let base = node_base(node);
    let rows = db
        .prepare(
            "SELECT json_extract(payload_json,'$.node') FROM runtime_events
             WHERE task_id=?1 AND type='ASSIGNMENT_RETRIED'
               AND json_extract(payload_json,'$.failure_class')='runtime_restart'
               AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=?1
                   AND (e.type IN ('TASK_PROGRESS','TASK_REOPENED','OWNER_RETRY_REQUESTED')
                     OR (e.type='OWNER_TASK_RESUMED'
                         AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0)",
        )?
        .query_map([task], |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .iter()
        .filter(|n| n.as_deref().is_some_and(|n| node_base(n) == base))
        .count())
}

fn infrastructure_failure_words(class: &str, ru: bool) -> &'static str {
    match (class, ru) {
        ("runtime_restart", false) => "the service keeps restarting while it works",
        ("runtime_restart", true) => "сервис продолжает перезапускаться во время работы",
        ("capacity_unavailable", false) => "no engine capacity is available for it",
        ("capacity_unavailable", true) => "для неё нет доступной ёмкости движка",
        ("sandbox_unavailable", false) => "its command sandbox cannot be prepared",
        ("sandbox_unavailable", true) => "не удаётся подготовить песочницу команд",
        ("verifier_environment", false) => "the verification environment keeps failing",
        ("verifier_environment", true) => "окружение проверки продолжает падать",
        ("authorization_loss", false) => "the engine login was lost",
        ("authorization_loss", true) => "потеряна авторизация движка",
        (_, false) => "its engine session keeps failing for reasons outside the work",
        (_, true) => "её сессия движка продолжает падать по причинам вне самой работы",
    }
}

/// Growing waits (5, 10, 20 minutes) a node lineage takes after its infrastructure
/// retry budget is spent, before a delivery decision.
pub const INFRASTRUCTURE_WAITS_BEFORE_PAUSE: usize = 3;
/// Waits after [`RESTART_RETRY_CAP`] restarts without progress before handoff.
pub const RESTART_WAITS_BEFORE_PAUSE: usize = 2;
/// The runtime's record that a node whose infrastructure budget is spent keeps
/// retrying on a growing delay: never an owner question.
pub const INFRASTRUCTURE_WAIT_DECIDED: &str = "INFRASTRUCTURE_WAIT_DECIDED_BY_RUNTIME";

/// The runtime's decision for a node whose infrastructure budget is spent (`over` is
/// the number of losses past the budget, 0 for the first). Waiting for engine capacity
/// keeps waiting (`CAPACITY_WAIT_DECIDED_BY_RUNTIME`); any other class retries on the
/// growing delay, recorded once per series (`INFRASTRUCTURE_WAIT_DECIDED_BY_RUNTIME`),
/// and once the final wait has been used the exhausted node is held until
/// independent work drains and the driver can request a delivery decision.
fn infrastructure_decision_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    class: &str,
    count: usize,
    over: usize,
    limit: usize,
) -> CoreResult<Option<Value>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state.terminal() || matches!(state, TaskState::Paused) {
        return Ok(None);
    }
    let key = loop_key("worker_infrastructure", node, class);
    if class == "capacity_unavailable" {
        // Waiting for engine capacity is the runtime's own decision, never an owner
        // question: the node keeps waiting on the growing delay and the decision is
        // recorded once for the owner to see.
        let recorded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
               AND json_extract(payload_json,'$.key')=?)",
            (task, CAPACITY_WAIT_DECIDED, &key),
            |r| r.get(0),
        )?;
        if !recorded {
            event_tx(
                db,
                task,
                CAPACITY_WAIT_DECIDED,
                json!({"key":key,"node":node_base(node),"class":class,"count":count,
                    "revision":revision,"decided_by":"runtime",
                    "decision":"keep_waiting","reason":"capacity_wait_is_a_process_matter"}),
            )?;
        }
        return Ok(None);
    }
    if over < limit {
        if over == 0 {
            event_tx(
                db,
                task,
                INFRASTRUCTURE_WAIT_DECIDED,
                json!({"key":key,"node":node_base(node),"class":class,"count":count,
                    "revision":revision,"decided_by":"runtime","decision":"retry_on_growing_delay",
                    "waits_before_handoff":limit}),
            )?;
        }
        return Ok(None);
    }
    let ru = domain::task_language_tx(db, task)? == "ru";
    let waits: Vec<String> = (0..limit)
        .map(|n| format!("{}", (infrastructure_wait(n) / 60.0).round() as i64))
        .collect();
    let tried = if ru {
        vec![
            format!("{} автоматических повторов", count - over - 1),
            format!("повторы после пауз {} минут", waits.join(", ")),
        ]
    } else {
        vec![
            format!("{} automatic retries", count - over - 1),
            format!("retries after waits of {} minutes", waits.join(", ")),
        ]
    };
    Ok(Some(json!({
        "reason":class, "tried":tried, "blocked":infrastructure_failure_words(class, ru),
        "items":[node], "details":{"key":key,"node_id":node,"class":class,"count":count,
            "revision":revision,"waits_after_budget":over}
    })))
}

/// The owner's answer to the infrastructure question (called by the generic answer
/// path with the saved question): `retry_now`, or any answer that names no other
/// option, lifts the node's hold (`OWNER_RETRY_REQUESTED`); `pause` and `close_as_is`
/// are carried out by the owner control that delivered the choice. Always recorded.
pub fn infrastructure_answer_tx(
    db: &Transaction<'_>,
    task: &str,
    saved: &Value,
    text: &str,
    selected: Option<usize>,
) -> CoreResult<()> {
    let ids = saved["option_ids"].as_array().cloned().unwrap_or_default();
    let labels = saved["options"].as_array().cloned().unwrap_or_default();
    let first = text.lines().next().unwrap_or("").trim();
    let index = selected
        .or_else(|| labels.iter().position(|l| l.as_str() == Some(first)))
        .or_else(|| ids.iter().position(|i| i.as_str() == Some(first)))
        .or_else(|| first.parse::<usize>().ok().and_then(|n| n.checked_sub(1)));
    let choice = index
        .and_then(|i| ids.get(i))
        .and_then(Value::as_str)
        .unwrap_or("retry_now");
    event_tx(
        db,
        task,
        "INFRASTRUCTURE_QUESTION_ANSWERED",
        json!({"question_id":saved["question_id"],"choice":choice,
            "node":saved["runtime_infra"]["node"],"class":saved["runtime_infra"]["class"]}),
    )?;
    if choice == "replan" {
        // The owner's replan goes through the ordinary technical stop: the task's
        // coordinator takes over and submits a fresh plan. A refused stop (the task
        // is not stoppable now) leaves the answer recorded and changes nothing else.
        event_tx(
            db,
            task,
            "OWNER_REPLAN_REQUESTED",
            json!({"question_id":saved["question_id"],"node":saved["runtime_infra"]["node"]}),
        )?;
        db.execute_batch("SAVEPOINT owner_replan")?;
        match domain::stop_tx(db, task, "owner_requested_replan") {
            Ok(_) => db.execute_batch("RELEASE owner_replan")?,
            Err(_) => db.execute_batch("ROLLBACK TO owner_replan; RELEASE owner_replan")?,
        }
    }
    if choice == "retry_now" {
        event_tx(
            db,
            task,
            "OWNER_RETRY_REQUESTED",
            json!({"request":format!("infrastructure_question:{}",saved["question_id"].as_str().unwrap_or(""))}),
        )?;
    }
    Ok(())
}
/// The node a review fix `_fix_<n>_<node>` repairs, else the node itself.
pub fn node_base(node: &str) -> &str {
    node.strip_prefix("_fix_")
        .and_then(|rest| rest.split_once('_'))
        .filter(|(n, _)| n.parse::<u32>().is_ok())
        .map(|(_, base)| base)
        .unwrap_or(node)
}
/// The infrastructure retries already counted for `node`'s lineage since the task
/// was last reopened, across plan revisions.
pub fn lineage_infrastructure_retries(
    db: &Connection,
    task: &str,
    node: &str,
) -> CoreResult<usize> {
    let base = node_base(node);
    let rows = db
        .prepare(
            "SELECT json_extract(payload_json,'$.node'),coalesce(json_extract(payload_json,'$.failure_class'),'')
             FROM runtime_events WHERE task_id=?1 AND type='ASSIGNMENT_RETRIED'
             AND json_extract(payload_json,'$.failed_at') IS NOT NULL
             AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=?1
                 AND (e.type='TASK_REOPENED' OR (e.type='OWNER_TASK_RESUMED'
                      AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0)",
        )?
        .query_map([task], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .iter()
        .filter(|(n, class)| {
            n.as_deref().is_some_and(|n| node_base(n) == base)
                && infrastructure_class(class)
                && !interruption(class)
        })
        .count())
}
#[derive(Debug, Clone, Copy)]
pub struct RetryWindow {
    pub first_delay: f64,
    pub max_delay: f64,
    pub window: f64,
}
impl Default for RetryWindow {
    fn default() -> Self {
        Self {
            first_delay: 5.0,
            max_delay: 60.0,
            window: 600.0,
        }
    }
}
#[derive(Debug, PartialEq)]
pub struct WindowDecision {
    pub may_retry: bool,
    pub retry_number: usize,
    pub delay: f64,
}
pub fn windowed_retry(times: &[f64], now: f64, window: RetryWindow) -> CoreResult<WindowDecision> {
    if !now.is_finite()
        || window.first_delay < 0.0
        || window.max_delay < window.first_delay
        || window.window <= 0.0
        || !window.first_delay.is_finite()
        || !window.max_delay.is_finite()
        || !window.window.is_finite()
        || times.iter().any(|t| !t.is_finite() || *t > now)
        || times.windows(2).any(|p| p[0] > p[1])
    {
        return refuse("invalid_retry_window");
    }
    let mut start = times.len().saturating_sub(1);
    while start > 0 && times[start] - times[start - 1] <= window.window {
        start -= 1;
    }
    let number = (times.len() - start).max(1);
    let may_retry = times.is_empty() || (now - times[start]).max(0.0) < window.window;
    Ok(WindowDecision {
        may_retry,
        retry_number: number,
        delay: if may_retry {
            (window.first_delay * 2f64.powi((number - 1).min(1024) as i32)).min(window.max_delay)
        } else {
            0.0
        },
    })
}
/// Observation is for this exact provisioned attempt, collected by EngineDriver
/// before entering the transaction. Unknown is never absence.
pub struct RetryObservation<'a> {
    pub assignment: &'a str,
    pub attempt: Option<&'a str>,
    pub process: ProcessObservation,
    pub now: f64,
    pub window: RetryWindow,
}
pub fn retry_lost_tx(
    db: &Transaction<'_>,
    task: &str,
    observed: &RetryObservation<'_>,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Reviewing) {
        return refuse("retry_not_expected");
    }
    let assignment = observed.assignment;
    let row:Option<(String,i64,Option<String>,String)>=db.query_row("SELECT node_id,revision,result_json,status FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task,assignment),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (node, rev, result, status) = row.ok_or(CoreError::Refused("stale_assignment"))?;
    if rev != revision || result.is_some() || !["running", "failed"].contains(&status.as_str()) {
        return refuse("lost_worker_result_changed");
    }
    let provision: Option<Option<String>> = db
        .query_row(
            "SELECT attempt_id FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    if provision.as_ref().map(|v| v.as_deref()) != observed.attempt.map(Some) {
        // None/None is the positively unprovisioned case.
        if !(provision.is_none() && observed.attempt.is_none()) {
            return refuse("retry_attempt_changed");
        }
    }
    if provision.is_some() && observed.process != ProcessObservation::ConfirmedExited {
        return refuse("lost_worker_termination_unconfirmed");
    }
    let published:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM task_events WHERE task_id=? AND event_type='worker_result' AND superseded=0
        AND assignment_ref IN (?,?))",(task,assignment,observed.attempt),|r|r.get(0))?;
    if published {
        return refuse("lost_worker_result_changed");
    }
    let refusal = observed
        .attempt
        .map(|attempt| worker_refusal_observed(db, task, assignment, attempt))
        .transpose()?
        .unwrap_or(false);
    let mut wait = waits::current_tx(db, task, assignment)?;
    if wait
        .as_ref()
        .is_some_and(|wait| wait["kind"] == "dependency" && wait["status"] == "checkpoint")
    {
        return refuse("worker_wait_not_ready");
    }
    let preserved = match wait.as_ref() {
        Some(w) => waits::preserved_tx(db, w)?,
        None => false,
    };
    let mut restart_question = false;
    for candidate in waits::projection_tx(db, task)? {
        if candidate["assignment_ref"] == assignment
            && candidate["attempt_id"].as_str() == observed.attempt
            && waits::restart_question_current(db, &candidate)?
        {
            restart_question = true;
            break;
        }
    }
    // A restart question must be rebound before continuation is scheduled. If
    // we mark it `continued` here, the replacement request can no longer find
    // the durable card and an answer delivered during the boot/retry race is
    // stranded. The ordinary retry path orphans it and rebinds the same card.
    let continuing = preserved && !restart_question;
    if !refusal
        && continuing
        && !(wait.as_ref().unwrap()["status"] == "ready"
            && waits::valid_tx(db, wait.as_ref().unwrap())?)
    {
        return refuse("worker_wait_not_ready");
    }
    let failure: Option<String> = db
        .query_row(
            "SELECT payload_json FROM task_events WHERE task_id=? AND assignment_ref=?
        AND event_type='assignment_failed' AND superseded=0
        AND (json_extract(payload_json,'$.attempt') IS NULL OR json_extract(payload_json,'$.attempt')=?)
        ORDER BY id DESC LIMIT 1",
            (task, assignment, observed.attempt),
            |r| r.get(0),
        )
        .optional()?;
    let mut failure: Value = serde_json::from_str(failure.as_deref().unwrap_or("{}"))?;
    if failure["error"] == "native_task_interrupted" && failure["failure_class"] == "runtime_restart" {
        if let Some(attempt) = observed.attempt.filter(|id| failure["attempt"].as_str() == Some(*id)) {
            if let Some(evidence) = interrupted_by_owner(db, task, assignment, attempt)? {
                apply_owner_pause(&mut failure, evidence);
            }
        }
    }
    let reason = failure["error"].as_str().unwrap_or("");
    let class = failure["failure_class"].as_str().unwrap_or(
        if reason.is_empty() || reason == "recovery_worker_lost" {
            "worker_lost"
        } else {
            ""
        },
    );
    let parked_answer = failure["ending"]["cause"] == "question_writer_retiring"
        && waits::projection_tx(db, task)?.into_iter().any(|w| {
            w["writer_retiring"] == true
                && w["assignment_ref"] == assignment
                && w["attempt_id"].as_str() == observed.attempt
                && w["revision"] == revision
                && w["node_id"] == node
        });
    // Exact already-authorized continuations and admission waits still use
    // the scheduling path. A lost turn cannot authorize a replacement turn.
    if refusal
        || !(continuing || restart_question || parked_answer || class == "capacity_unavailable")
    {
        if status == "running" {
            if let Some(attempt) = observed.attempt {
                release_lost_capacity_tx(db, task, attempt)?;
            }
            retire_claim_tx(
                db,
                task,
                revision,
                &node,
                assignment,
                observed.attempt,
                if refusal {
                    "worker_refusal"
                } else if observed.attempt.is_some()
                    && failure["attempt"].as_str() == observed.attempt
                    && interruption(class)
                {
                    class
                } else {
                    "worker_attempt_lost"
                },
                &failure,
            )?;
        }
        return Ok(());
    }
    if [
        "refusal",
        "provider_restriction",
        "cancellation",
        "no_available_route",
        "pinned_route_unavailable",
        "invalid_routing_overrides",
        "route_denied",
    ]
    .contains(&reason)
        || reason.starts_with("fallback_refused:") && class != "capacity_unavailable"
    {
        return refuse("worker_failure_not_retryable");
    }
    if reason.starts_with("engine_authentication_required:") {
        return refuse("engine_authentication_required");
    }
    let retries: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
         AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?",
        (task, &node, revision),
        |row| row.get(0),
    )?;
    // What the runtime recorded of the lost attempt's engine session: `saved` when its
    // configuration (engine session id) is on record, so the replacement may continue
    // it with `session/load` where the engine advertises it ([`crate::session_resume`]);
    // `absent` when the attempt never recorded one.
    let session_saved: bool = provision.is_some()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_SESSION_CONFIGURED'
              AND json_extract(payload_json,'$.assignment')=? AND json_type(payload_json,'$.session')='text')",
            (task, assignment),
            |r| r.get(0),
        )?;
    let mut retry = json!({"node":node,"revision":revision,"retry":retries+1,"previous_assignment":assignment,
        "observed_session":if session_saved{"saved"}else if provision.is_some(){"absent"}else{"not_provisioned"},"failure_class":class});
    // Why the attempt ended, as the runtime observed it (engine exit, transport close,
    // runtime cancel, owner pause, restart, a bounded redacted stderr tail).
    if failure["ending"].is_object() {
        retry["ending"] = failure["ending"].clone();
    }
    if continuing || restart_question || parked_answer {
        retry["owner_wait_continuation"] = json!(true);
    } else {
        // Waiting for capacity is an admission decision, before a worker can
        // take a turn. Preserve the existing backoff without changing strategy.
        let since = crate::lifecycle::runtime_pause::last_resume(db, task)?;
        let routed: usize = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?
             AND json_extract(payload_json,'$.route_failure')=1 AND id>?",
            (task, &node, revision, since),
            |r| r.get::<_, i64>(0),
        )? as usize;
        retry["route_failure"] = json!(true);
        if routed >= INFRASTRUCTURE_RETRY_CAP {
            let delay = infrastructure_wait(routed - INFRASTRUCTURE_RETRY_CAP);
            retry["infrastructure_wait"] = json!(true);
            retry["retry_not_before"] = json!(observed.now + delay);
            if routed == INFRASTRUCTURE_RETRY_CAP {
                loop_broken_tx(db, task, &node, class, routed + 1, delay)?;
            }
            infrastructure_decision_tx(
                db,
                task,
                &node,
                class,
                routed + 1,
                routed - INFRASTRUCTURE_RETRY_CAP,
                INFRASTRUCTURE_WAITS_BEFORE_PAUSE,
            )?;
        }
    }
    if let Some(attempt) = observed.attempt {
        let reverify = effects::retry_evidence(db, task, assignment, attempt, class)?;
        if !reverify.is_empty() {
            retry["reverify"] = json!(reverify);
        }
        release_lost_capacity_tx(db, task, attempt)?;
    }
    retry["retry_basis"] = retry_basis(assignment, observed.attempt);
    domain::revoke_tx(db, task, Some(assignment))?;
    domain::graph_attempt_tx(
        db,
        task,
        assignment,
        "failed",
        Some(if continuing {
            "owner_wait_continued"
        } else {
            "recovered_replacement"
        }),
    )?;
    if continuing {
        let w = wait.as_mut().unwrap();
        w["status"] = json!("continued");
        waits::change_tx(db, w)?;
        event_tx(
            db,
            task,
            "WORKER_WAIT_CONTINUATION_SCHEDULED",
            json!({"wait":w,"node_id":node,"revision":revision}),
        )?;
    } else {
        waits::cancel_tx(
            db,
            task,
            Some(assignment),
            if restart_question || class == "runtime_restart" {
                "runtime_restart"
            } else {
                "recovered_replacement"
            },
            "orphaned",
        )?;
    }
    let changed=db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE task_id=? AND assignment_ref=? AND result_json IS NULL",
        (task,assignment))?;
    if changed != 1 {
        return refuse("lost_worker_result_changed");
    }
    event_tx(db, task, "ASSIGNMENT_RETRIED", retry)?;
    Ok(())
}

/// The exact worker process is confirmed exited. This releases its worker slot;
/// command processes and their receipts still have their own settlement fence.
fn release_lost_capacity_tx(db: &Transaction<'_>, task: &str, attempt: &str) -> CoreResult<()> {
    db.execute(
        "UPDATE capacity_reservations SET state='released',updated_at=?,release_observation='process_exited'
         WHERE task_id=? AND attempt_id=? AND state IN ('reserved','ambiguous')",
        (crate::now(), task, attempt),
    )?;
    Ok(())
}

pub(crate) fn exhausted(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
          AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
          AND json_type(payload_json,'$.infrastructure_exhausted')='object')",
        (task, revision, node),
        |r| r.get(0),
    )?)
}

/// Only after ordinary claims, independent timers, checkout transfers and
/// owner input have had priority. No worker attempt is launched here.
pub fn route_exhausted_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    use crate::lifecycle::{automatic, loop_guard, stall, steering};
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Reviewing) {
        return Ok(false);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT json_extract(e.payload_json,'$.infrastructure_exhausted')
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
           AND n.revision=?2 AND n.node_id=json_extract(e.payload_json,'$.node')
         WHERE e.task_id=?1 AND e.type='ASSIGNMENT_RETRIED'
           AND json_extract(e.payload_json,'$.revision')=?2
           AND json_type(e.payload_json,'$.infrastructure_exhausted')='object'
           AND n.status='pending' AND n.assignment_ref IS NULL AND n.result_json IS NULL
         ORDER BY e.id LIMIT 1",
            (task, revision),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(false) };
    let mut facts: Value = serde_json::from_str(&raw)?;
    let node = facts["details"]["node_id"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    if !steering::pending(db, task)?.is_empty()
        || domain::owner_stop_unhandled_tx(db, task)?
        || domain::coordinator_stop_pending(db, task)?
        || !stall::handoff_ready(
            db,
            task,
            revision,
            &std::collections::BTreeSet::from([node.to_owned()]),
        )?
    {
        return Ok(false);
    }
    let unfinished = stall::unfinished(db, task, revision, Some(node))?;
    facts["details"]["undelivered"] = json!(unfinished);
    let key = facts["details"]["key"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let history = loop_guard::history(db, task, key, false)?;
    automatic::delivery::stage_tx(db, task, &history, facts)?;
    Ok(true)
}

/// The delay of the `n`-th (0-based) loss after a lineage's infrastructure budget
/// is spent: [`INFRASTRUCTURE_WAIT_FIRST`] doubling up to [`INFRASTRUCTURE_WAIT_MAX`].
pub fn infrastructure_wait(n: usize) -> f64 {
    (INFRASTRUCTURE_WAIT_FIRST * 2f64.powi(n.min(16) as i32)).min(INFRASTRUCTURE_WAIT_MAX)
}
/// The loop key of a repeated failure: `kind | node lineage | subject`.
pub fn loop_key(kind: &str, node: &str, subject: &str) -> String {
    crate::digest(format!("{kind}|{}|{subject}", node_base(node)).as_bytes())
}
/// `LOOP_BROKEN` for a lineage whose infrastructure budget is spent: the node keeps
/// waiting on the runtime's growing delay, without a rung, a replan or a model call
/// until the delay ends.
fn loop_broken_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    class: &str,
    count: usize,
    delay: f64,
) -> CoreResult<()> {
    event_tx(
        db,
        task,
        "LOOP_BROKEN",
        json!({"key":loop_key("worker_lost",node,class),"kind":"worker_lost","node":node,"count":count,
            "action":"infrastructure_wait","limits":[],"failure_class":class,"retry_delay":delay}),
    )?;
    Ok(())
}
/// A fixed observation, not an engine message or an authority decision.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkerRefusal {
    AcpRefusal,
    CodexWarning,
    UnboundCodexWarning,
}

impl WorkerRefusal {
    fn code(self) -> &'static str {
        match self {
            Self::AcpRefusal => "acp_refusal",
            Self::CodexWarning => "codex_warning",
            Self::UnboundCodexWarning => "codex_warning_unbound",
        }
    }

    pub fn holds(self) -> bool {
        self != Self::UnboundCodexWarning
    }
}

/// Persist the observation with the prompt settlement. A committed result, a
/// stopped worker, and a replaced channel/epoch each win over a late notice.
pub fn record_worker_refusal_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    observation: WorkerRefusal,
) -> CoreResult<bool> {
    let identity: Option<(String, String)> = db.query_row(
        "SELECT c.assignment_id,c.attempt_id FROM trusted_channels c
           JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
           JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
           JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
           JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.idempotency_key=c.assignment_id
             AND p.attempt_id=c.attempt_id AND p.channel_id=c.channel_id
         WHERE c.task_id=? AND c.channel_id=? AND c.role='worker' AND c.revoked_at IS NULL
           AND t.state='EXECUTING' AND n.stage='execution' AND n.status='running'
           AND n.result_json IS NULL",
        (task, channel),
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((assignment, attempt)) = identity else {
        return Ok(false);
    };
    let code = observation.code();
    let seen: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='WORKER_REFUSAL_OBSERVED'
         AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.observation')=?)",
        (task, &attempt, code), |row| row.get(0),
    )?;
    if !seen {
        event_tx(
            db,
            task,
            "WORKER_REFUSAL_OBSERVED",
            json!({
                "assignment_ref":assignment,"attempt":attempt,"channel_id":channel,"observation":code
            }),
        )?;
        crate::workspace::record_conversation_update_tx(
            db,
            task,
            &json!({"sessionUpdate":"workspace_worker_refusal","observation":code}),
            &crate::now(),
        )?;
    }
    Ok(observation.holds())
}

fn worker_refusal_observed(
    db: &Connection,
    task: &str,
    assignment: &str,
    attempt: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='WORKER_REFUSAL_OBSERVED'
         AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.attempt')=?
         AND json_extract(payload_json,'$.observation') IN ('acp_refusal','codex_warning'))",
        (task, assignment, attempt), |r| r.get(0),
    )?)
}

/// Retire a failed pre-launch or settled claim without changing the graph or
/// issuing a replacement. The caller has authenticated the current owner.
pub fn retire_worker_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    let (state, current_revision) = domain::task_tx(db, task)?;
    if revision != current_revision || !matches!(state, TaskState::Executing | TaskState::Reviewing)
    {
        return Ok(false);
    }
    let claim: Option<(String, Option<String>)> = db.query_row(
        "SELECT n.node_id,p.attempt_id FROM runtime_nodes n LEFT JOIN delegation_provisioning p
           ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         WHERE n.task_id=?1 AND n.revision=?2 AND n.assignment_ref=?3
           AND n.status='running' AND n.result_json IS NULL
           AND (p.idempotency_key IS NULL OR (p.status='terminated' AND p.attempt_id IS NOT NULL))
           AND NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.task_id=?1
             AND (r.attempt_id=p.attempt_id OR r.assignment_ref=n.assignment_ref) AND r.state!='released')
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=?1)
           AND NOT EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=?1 AND e.event_type='worker_result'
             AND e.superseded=0 AND e.assignment_ref IN (?3,p.attempt_id))",
        (task, revision, assignment), |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((node, attempt)) = claim else {
        return Ok(false);
    };
    if waits::current_tx(db, task, assignment)?.is_some()
        || effects::claim_blocked(db, task, assignment, attempt.as_deref())?
    {
        return Ok(false);
    }
    retire_claim_tx(
        db,
        task,
        revision,
        &node,
        assignment,
        attempt.as_deref(),
        reason,
        &Value::Null,
    )?;
    Ok(true)
}

fn retire_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    attempt: Option<&str>,
    reason: &str,
    failure: &Value,
) -> CoreResult<()> {
    // Successful sibling results, prior checks and the failed binding remain
    // attached to the original graph. Lost command outcomes are reconciled
    // at the coordinator boundary after independent processes have drained.
    domain::revoke_tx(db, task, Some(assignment))?;
    waits::cancel_tx(db, task, Some(assignment), reason, "orphaned")?;
    domain::graph_attempt_tx(db, task, assignment, "failed", Some(reason))?;
    db.execute(
        "UPDATE runtime_nodes SET status='failed' WHERE task_id=? AND revision=? AND node_id=? AND assignment_ref=?",
        (task, revision, node, assignment),
    )?;
    let mut reports = db.prepare(
        "SELECT DISTINCT p.id FROM runtime_requests r JOIN trusted_channels c
           ON c.channel_id=r.actor AND c.task_id=r.task_id
         JOIN reports p ON p.task_id=r.task_id AND p.id=json_extract(r.result_json,'$.result.report_id')
         WHERE r.task_id=? AND c.assignment_id=? AND c.attempt_id=?
           AND r.operation='write_report' AND json_extract(r.result_json,'$.complete')=1
         ORDER BY p.created_at DESC,p.id LIMIT 9",
    )?.query_map((task, assignment, attempt), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let more_reports = reports.len() > 8;
    reports.truncate(8);
    let mut commands = db.prepare(
        "SELECT DISTINCT coalesce(json_extract(r.result_json,'$.tool_call_ref'),
            json_extract(r.result_json,'$.reply.structuredContent.tool_call_ref')) AS ref
         FROM runtime_requests r JOIN trusted_channels c ON c.channel_id=r.actor AND c.task_id=r.task_id
         WHERE r.task_id=? AND c.assignment_id=? AND c.attempt_id=?
           AND r.operation IN ('command_run','outside_command') AND ref IS NOT NULL
         ORDER BY r.rowid DESC LIMIT 9",
    )?.query_map((task, assignment, attempt), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let more_commands = commands.len() > 8;
    commands.truncate(8);
    event_tx(
        db,
        task,
        "WORKER_FAILED",
        json!({
            "revision":revision,"node":node,"assignment_ref":assignment,"attempt_id":attempt,
            "reason":reason,"coordinator_recovery":true,
            "cause":failure["error"],"failure_class":failure["failure_class"],"ending":failure["ending"],
            "retry_basis":retry_basis(assignment,attempt),
            "partial_reports":reports,"more_partial_reports":more_reports,
            "command_receipts":commands,"more_command_receipts":more_commands
        }),
    )?;
    if let Some(attempt) = attempt {
        crate::workspace::record_worker_conversation_outcome_tx(db, task, assignment, attempt)?;
    }
    Ok(())
}

/// Retire only a known failed claim while another branch can still progress.
/// The driver routes the original reason after independent work drains. A
/// failure is neither a worker result nor an owner request to stop work.
pub fn fail_parallel_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    if !(crate::lifecycle::automatic::route_blocked(reason)
        || matches!(
            reason,
            "worker_retry_limit"
                | "worker_reassignment_required"
                | "visual_evidence_unavailable"
                | "visual_evidence_engine_unavailable"
                | "visual_evidence_scope_refused"
                | "visual_evidence_budget_exceeded"
        ))
        || domain::task_tx(db, task)? != (TaskState::Executing, revision)
    {
        return Ok(false);
    }
    let claim: Option<(String, Option<String>)> = db.query_row(
        "SELECT n.node_id,p.attempt_id FROM runtime_nodes n LEFT JOIN delegation_provisioning p
           ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         WHERE n.task_id=?1 AND n.revision=?2 AND n.assignment_ref=?3
           AND n.status='running' AND n.result_json IS NULL
           AND (p.idempotency_key IS NULL OR (p.status='terminated' AND p.attempt_id IS NOT NULL))
           AND NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.task_id=?1
             AND (r.attempt_id=p.attempt_id OR r.assignment_ref=n.assignment_ref) AND r.state!='released')
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=?1)
           AND NOT EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=?1 AND e.event_type='worker_result'
             AND e.superseded=0 AND e.assignment_ref IN (?3,p.attempt_id))",
        (task,revision,assignment), |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?;
    let Some((node, attempt)) = claim else {
        return Ok(false);
    };
    if !waits::dependency::independent_work(db, task, revision, Some(&node))?
        || waits::current_tx(db, task, assignment)?.is_some()
        || effects::claim_blocked(db, task, assignment, attempt.as_deref())?
    {
        return Ok(false);
    }
    domain::revoke_tx(db, task, Some(assignment))?;
    domain::graph_attempt_tx(db, task, assignment, "failed", Some(reason))?;
    db.execute(
        "UPDATE runtime_nodes SET status='failed' WHERE task_id=? AND revision=? AND node_id=? AND assignment_ref=?",
        (task,revision,&node,assignment),
    )?;
    event_tx(
        db,
        task,
        "WORKER_FAILED",
        json!({
            "revision":revision,"node":node,"assignment_ref":assignment,"attempt_id":attempt,
            "reason":reason,"deferred_handoff":true
        }),
    )?;
    Ok(true)
}

/// Record why an attempt of `assignment` ended without an accepted result, as the
/// `assignment_failed` event [`retry_lost_tx`] classifies its retry by: `cause` (what
/// the runtime observed), its failure `class` (see [`INFRASTRUCTURE_CLASSES`]; the
/// rest are quality classes) and the bounded `ending` facts (exit status or signal,
/// transport close, runtime cancel, stderr tail). Once per attempt; an attempt with
/// a recorded worker result records nothing.
pub fn record_attempt_ending_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    attempt: &str,
    cause: &str,
    class: &str,
    ending: &Value,
) -> CoreResult<bool> {
    let published: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_events WHERE task_id=? AND event_type='worker_result'
         AND superseded=0 AND assignment_ref IN (?,?))",
        (task, assignment, attempt),
        |r| r.get(0),
    )?;
    if published {
        return Ok(false);
    }
    let payload = json!({"error":cause,"failure_class":class,"attempt":attempt,"ending":ending});
    let changed = db.execute(
        "INSERT OR IGNORE INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
         VALUES (?,'assignment_failed',?,?,?,'native-runtime',?)",
        (
            task,
            assignment,
            format!("attempt-ended:{attempt}"),
            payload.to_string(),
            crate::now(),
        ),
    )?;
    if changed == 1 {
        if class == "authorization_loss" && cause.starts_with("engine_authentication_required") {
            let route: Option<(String, String, String)> = db.query_row(
                "SELECT json_extract(payload_json,'$.connection_id'),json_extract(payload_json,'$.engine'),
                        json_extract(payload_json,'$.model') FROM runtime_events
                 WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED' AND json_extract(payload_json,'$.assignment_ref')=?
                 ORDER BY id DESC LIMIT 1", (task, assignment),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).optional()?;
            if let Some((connection, engine, model)) = route {
                event_tx(
                    db,
                    task,
                    "ROUTE_UNAVAILABLE",
                    json!({
                        "connection_id":connection,"engine":engine,"observed_model":model,
                        "reason":"engine_authentication_required","assignment_ref":assignment,
                        "observed_at_ms":chrono::Utc::now().timestamp_millis(),
                        "expires_at":(chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
                    }),
                )?;
            }
        }
        event_tx(
            db,
            task,
            "ATTEMPT_ENDED",
            json!({"assignment_ref":assignment,"attempt":attempt,"cause":cause,"failure_class":class,"ending":ending}),
        )?;
        crate::workspace::record_worker_conversation_outcome_tx(db, task, assignment, attempt)?;
    }
    Ok(changed == 1)
}
/// An infrastructure pause of the task (`AUTOMATIC_PAUSED`, `pause_kind:
/// infrastructure`): no rung, no replan and no model call; the runtime rechecks it
/// itself and the no-progress notice tells the owner. `details` carries the reason,
/// the loop key and what repeated.
pub fn infrastructure_pause_tx(db: &Transaction<'_>, task: &str, details: Value) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state.terminal() || matches!(state, TaskState::Paused | TaskState::WaitingUser) {
        return Ok(());
    }
    let mut details = details;
    details["pause_kind"] = json!("infrastructure");
    details["revision"] = json!(revision);
    details["previous"] = json!(state);
    event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
    domain::state_tx(
        db,
        task,
        TaskState::Recovering,
        Some("automatic_continuation_paused"),
    )?;
    Ok(())
}

/// The fixed options of the runtime's stall question, in order. `retry_now` lets the
/// step try again (a fresh decision, and for a policy refusal the owner's explicit
/// go-ahead), `replan` hands the work to its coordinator through the ordinary technical
/// stop, `pause` is the owner pause, `close_as_is` the uncertified close.
/// The stall class of a coordinator that ended a planning turn without a plan after the
/// automatic senior consultation; its question carries only the three fixed options
/// of [`INFRASTRUCTURE_QUESTION_OPTIONS`].
pub const NO_PLAN_CLASS: &str = "consultation_no_plan";
pub const STALL_QUESTION_OPTIONS: [&str; 4] = ["retry_now", "replan", "pause", "close_as_is"];

fn stall_words(class: &str, ru: bool) -> &'static str {
    match (class, ru) {
        ("dependency_no_progress", false) => {
            "the step waits on a dependency and the coordinator ended two turns without a decision"
        }
        ("dependency_no_progress", true) => {
            "шаг ждёт зависимость, а координатор дважды завершил ход без решения"
        }
        (NO_PLAN_CLASS, false) => {
            "the coordinator ended its turn after the senior consultation without submitting a plan"
        }
        (NO_PLAN_CLASS, true) => {
            "координатор завершил ход после консультации старшего специалиста, не представив план"
        }
        (_, false) => "nothing is scheduled or running for it and no answer is awaited",
        (_, true) => "для неё ничего не запланировано и не выполняется, и ответа никто не ждёт",
    }
}

/// Only the watchdog and dependency decision pass their current observations here.
pub(crate) fn stall_delivery_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    class: &str,
    details: Value,
) -> CoreResult<bool> {
    use crate::lifecycle::{automatic, loop_guard};
    let (state, _) = domain::task_tx(db, task)?;
    if state.terminal() || matches!(state, TaskState::Paused | TaskState::WaitingUser) {
        return Ok(false);
    }
    let ru = domain::task_language_tx(db, task)? == "ru";
    let tried: Vec<String> = match (class, ru) {
        ("dependency_no_progress", false) => vec![
            "two coordinator decision turns on the same dependency".into(),
            "a replan of the step through its coordinator".into(),
        ],
        ("dependency_no_progress", true) => vec![
            "два хода координатора с решением по той же зависимости".into(),
            "перепланирование шага через координатора".into(),
        ],
        (NO_PLAN_CLASS, false) => vec![
            "the strategy ladder up to the senior consultation".into(),
            "a coordinator planning turn after the consultation".into(),
        ],
        (NO_PLAN_CLASS, true) => vec![
            "лестница стратегий вплоть до консультации старшего специалиста".into(),
            "ход планирования координатора после консультации".into(),
        ],
        (_, false) if details["technical_stop_refusal"].is_string() => {
            vec!["automatic recovery of the idle task".into()]
        }
        (_, true) if details["technical_stop_refusal"].is_string() => {
            vec!["автоматическое восстановление простаивающей задачи".into()]
        }
        (_, false) => vec![
            "automatic recovery of the idle task".into(),
            "a technical stop that handed the task to its coordinator".into(),
        ],
        (_, true) => vec![
            "автоматическое восстановление простаивающей задачи".into(),
            "техническая остановка с передачей задачи координатору".into(),
        ],
    };
    let history = loop_guard::history(db, task, &loop_key("stall_question", node, class), false)?;
    let items: Vec<_> = details["undelivered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str())
        .collect();
    Ok(automatic::delivery::stage_tx(
        db,
        task,
        &history,
        json!({"reason":class,"items":items,"tried":tried,
            "blocked":stall_words(class, ru),"details":details}),
    )? == TaskState::WaitingUser)
}

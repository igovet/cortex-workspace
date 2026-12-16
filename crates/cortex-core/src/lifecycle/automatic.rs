//! Runtime-owned continuation of every task (the no-stop policy). The runtime
//! records a continuation on the strategy ladder, continues on the same rung
//! for infrastructure interruptions, or waits as recorded. The sixth series
//! of identical coordinator turn interruptions without progress goes to the
//! technical recovery consultation instead of another cooldown. Exhausted
//! coordinator recovery stays owed with a bounded cooldown until its coordinator
//! records a grounded continuation. Other exhausted loops can pause with a report.
//! AUTOMATIC_POLICY_BOUND marks a task
//! an Automatic sprint started (its finish and file-tool rules); the continuation
//! itself applies to every task. Events are additive in format 12.
pub(crate) use super::effects::require_commands_settled;
use super::effects::{self, Purpose};
pub use super::effects::{
    has_unsettled_execution_effects, settle_unknown_effects_tx, unknown_effects,
};
use super::{domain, event_tx, obstacles, plan, waits};
use crate::{CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub const POLICY: &str = "automatic_continuation";
const PENDING: &str = "automatic_continuation_pending";
const PAUSED: &str = "automatic_continuation_paused";
pub const TECHNICAL_CONSULTATION: &str = "technical_consultation";
pub const TARGETED_REPAIR: &str = "targeted_repair";
pub(crate) mod delivery;
pub use delivery::route_prior_exhaustion_tx;
mod interrupted_review;
mod review_restart;
pub use interrupted_review::admit_review_packet_tx;
pub(super) use interrupted_review::offer_tx as offer_interrupted_review_tx;
pub const RESUME_REVIEW: &str = "resume_review";
mod technical;
pub use technical::coordinator_recovery as consultation_is_coordinator_recovery;
pub(super) use technical::technical_question_tx;
pub use technical::{
    admit_consultation_tx, consultation_admitted, consultation_question_actions,
    finish_consultation_tx, mediate_legacy_stop_tx, owner_decision_required,
    recover_targeted_decision_tx, ConsultationAdmission, ConsultationDecision,
    CONSULTATION_ATTEMPT_LIMIT, CONSULTATION_RETRY_LIMIT,
};
/// The stop reason of a store error inside a runtime transition (`CoreError::Sql` or
/// `Io`), and the blocker the task keeps in its own state after the driver retried it.
pub const STORAGE_HELD_REASON: &str = "storage_unavailable";
pub const STORAGE_HELD_BLOCKER: &str = "runtime_storage_transition_failed";
/// Strategies available for a coordinator decision, subject to the stop evidence.
/// - `repair`: a fresh plan that repairs the recorded failure on the current routes;
/// - `escalate_route`: workers run on escalated routes (a stronger tier, preferably
///   the other engine than the failed attempt) from here on;
/// - `consult`: the senior consultant is asked and its advice joins the next plan;
/// - `reassign`: the failed work goes to another role or a different decomposition,
///   and the coordinator itself moves to another qualified model when one exists.
///
/// Escalated routing applies to the revision after an escalating rung and to the work
/// that fell short (`node_escalated`).
pub const STRATEGIES: [&str; 4] = ["repair", "escalate_route", "consult", "reassign"];
/// Maximum ordinary strategy decisions before bounded technical diagnosis
/// for a coordinator that repeatedly ends turns without making progress.
pub const COORDINATOR_NO_PROGRESS_RUNGS: usize = 2;
pub(super) const COORDINATOR_NO_PROGRESS_LIMIT: i64 = 3;
pub(super) const COORDINATOR_NO_PROGRESS: &str = "coordinator_no_progress_limit";
/// Model-facing note for every coordinator session.
pub const COORDINATOR_NOTE: &str = "Runtime no-stop policy: the runtime owns recovery and cooldowns. Do not ask the owner to choose recovery mechanics for a technical coordinator stop. Diagnose its evidence and submit a changed repair approach through the offered recovery tool. When the actual work requires the owner’s decision, ask a structured question naming the blocker and the available actions. Keep working on everything the answer does not block. When the runtime reports effects with an unknown outcome, re-verify them from the files, Git state and receipts before redoing them. Keep using the normal permission and access routes. Never waive required review or verification.";

/// The coordinator instruction for one rung of the ladder.
pub fn strategy_instruction(strategy: &str) -> &'static str {
    match strategy {
        RESUME_REVIEW => "Resume the independent review on its original plan and retain completed assignments and checks.",
        TARGETED_REPAIR => "Apply the coordinator's proposed correction to the reviewed findings in the existing plan. Recheck the repair independently.",
        "escalate_route" => {
            "Change approach: the runtime now routes workers on escalated routes (a stronger model, preferably the other engine than the failed attempt). Plan the repair so that it does not repeat the failed steps unchanged."
        }
        "consult" => {
            "Change approach: the runtime adds a senior consultant to the current plan. Evaluate the advice against the evidence. Keep what applies and explain any different approach. Preserve mandatory review and verification."
        }
        "reassign" => {
            "Change approach: give the failed work to a different role able to do it, or decompose it differently (smaller, independently checkable steps). Do not assign the same objective to the same role again."
        }
        "ask_owner" => {
            "A decision only the owner can make blocks the work. Call user_question_request now with one question and concrete options; do not plan, retry or escalate the blocked work before the owner answers."
        }
        "retry_unblocked" => {
            "The access or service that blocked this work is available again. Continue the same plan and retry only the blocked work; do not change an approach that failed only because of it."
        }
        _ => {
            "Link a repair to the failed step in the existing plan. Read the cited reports first and change what failed."
        }
    }
}

pub(crate) fn bind_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    event_tx(db, task, "AUTOMATIC_POLICY_BOUND", json!({"policy":POLICY}))?;
    Ok(())
}

pub fn enabled(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_POLICY_BOUND'
                AND actor='runtime' AND json_extract(payload_json,'$.policy')=?)",
        (task, POLICY),
        |r| r.get(0),
    )?)
}

/// Continuations that used a rung of the ladder: a `technical` stop (or one recorded
/// before stops were classified). An `ask_owner` continuation uses none.
fn count(db: &Connection, task: &str) -> CoreResult<i64> {
    if let Some(read) = crate::read_model::recovery(db, task)? {
        return Ok(read.continuation_count);
    }
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_CONTINUATION'
         AND coalesce(json_extract(payload_json,'$.class'),'technical')='technical'
         AND coalesce(json_extract(payload_json,'$.strategy'),'')<>?",
        (task, TECHNICAL_CONSULTATION),
        |r| r.get(0),
    )?)
}

fn latest(db: &Connection, task: &str, kind: &str) -> CoreResult<Option<(i64, Value)>> {
    if kind == "AUTOMATIC_CONTINUATION" {
        if let Some(read) = crate::read_model::recovery(db, task)? {
            return read
                .latest_continuation
                .map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
                .transpose();
        }
    }
    let row = db.query_row(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
        (task, kind),
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    ).optional()?;
    row.map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
        .transpose()
}

#[derive(Debug)]
pub struct Owed {
    pub event: i64,
    pub evidence: Value,
    pub external: bool,
    /// An obstacle pause (`pause_kind: obstacle`): the ids of its owner actions and
    /// external waits that are still open. The runtime rechecks them itself and
    /// resumes only once this is empty; no model is called meanwhile.
    pub waiting: Vec<Value>,
}

/// The pause kind of a task parked behind access, an outage or both.
pub const OBSTACLE_PAUSE: &str = "obstacle";

/// Only our exact hold can be resumed. Owner pause, cancellation and real questions
/// have separate authority and are never overridden. A pause an earlier version
/// recorded for the owner (`continuation_cap`, `owner_blocker`, `outcome_unknown`)
/// is owed like any continuation: the runtime resumes it by itself.
pub fn owed(db: &Connection, task: &str) -> CoreResult<Option<Owed>> {
    let hold: Option<String> = db
        .query_row(
            "SELECT blocker FROM runtime_tasks WHERE task_id=? AND state='RECOVERING'",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if !matches!(hold.as_deref(), Some(PENDING | PAUSED)) {
        // A loop question the owner answered: the runtime applies the answer itself.
        if let Some((event, mut evidence, answer)) = loop_answered(db, task)? {
            let waiting = apply_loop_answer(&mut evidence, answer);
            return Ok(Some(Owed {
                event,
                evidence,
                external: false,
                waiting,
            }));
        }
        return Ok(None);
    }
    let paused = hold.as_deref() == Some(PAUSED);
    let kind = if paused {
        "AUTOMATIC_PAUSED"
    } else {
        "AUTOMATIC_CONTINUATION"
    };
    let Some((event, mut evidence)) = latest(db, task, kind)? else {
        return Ok(None);
    };
    if evidence["strategy"] == TECHNICAL_CONSULTATION {
        evidence["technical_consultation"] = technical::status(db, task, event)?;
        return Ok(Some(Owed {
            event,
            evidence,
            external: false,
            waiting: Vec::new(),
        }));
    }
    // A broken loop continues only after its wait (`not_before`): until then the
    // runtime waits without any model call.
    let backoff: Vec<Value> = evidence["not_before"]
        .as_i64()
        .filter(|t| *t > unix_now())
        .map(|t| json!({"backoff_until":t}))
        .into_iter()
        .collect();
    if paused && evidence["pause_kind"] == INFRASTRUCTURE_PAUSE {
        // An infrastructure loop the runtime waits out; it resumes on its own rung.
        return Ok(Some(Owed {
            event,
            evidence,
            external: false,
            waiting: backoff,
        }));
    }
    if paused && evidence["pause_kind"] == OBSTACLE_PAUSE {
        let ids = evidence["obstacles"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let waiting = super::obstacles::still_open(db, task, &ids)?;
        return Ok(Some(Owed {
            event,
            evidence,
            external: false,
            waiting,
        }));
    }
    let external = paused && evidence["pause_kind"] == "external_blocker";
    if paused && !external {
        // A legacy pause does not supply a new coordinator strategy.
        if evidence["strategy_owner"] != "coordinator" && evidence["strategy"].is_null() {
            evidence["strategy"] = json!("resume_current");
            evidence["instruction"] = json!(INFRA_NOTE);
            evidence["switch_coordinator"] = json!(false);
        }
    }
    Ok(Some(Owed {
        event,
        evidence,
        external,
        waiting: if external { Vec::new() } else { backoff },
    }))
}

/// The latest explicit coordinator strategy controls escalation status. Without
/// such a decision, retain the legacy escalation history since the task reopened.
pub fn escalated(db: &Connection, task: &str) -> CoreResult<bool> {
    let chosen: Option<String> = db.query_row(
        "SELECT json_extract(payload_json,'$.strategy') FROM runtime_events WHERE task_id=?1
         AND type='AUTOMATIC_CONTINUATION' AND json_extract(payload_json,'$.strategy_owner')='coordinator'
         AND json_extract(payload_json,'$.strategy') IN ('repair','escalate_route','consult','reassign','targeted_repair')
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
         ORDER BY id DESC LIMIT 1", [task], |row| row.get(0)).optional()?;
    if let Some(strategy) = chosen {
        return Ok(strategy == "escalate_route");
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1
            AND (type='AUTOMATIC_CONTINUATION' AND json_extract(payload_json,'$.strategy') IN ('escalate_route','consult','reassign')
                 OR type='AUTOMATIC_PAUSED' AND json_extract(payload_json,'$.pause_kind') IN ('continuation_cap','owner_blocker'))
            AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
        [task],
        |r| r.get(0),
    )?)
}

fn coordinator_strategy_for_revision(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT json_extract(e.payload_json,'$.evidence.strategy') FROM runtime_events e
         WHERE e.task_id=?1 AND e.type='AUTOMATIC_RESUMED'
           AND json_extract(e.payload_json,'$.evidence.strategy_owner')='coordinator'
           AND json_extract(e.payload_json,'$.evidence.strategy')!='targeted_repair'
           AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
           AND (SELECT json_extract(p.payload_json,'$.revision') FROM runtime_events p WHERE p.task_id=e.task_id
             AND p.type='PLAN_ACCEPTED' AND p.id>e.id ORDER BY p.id LIMIT 1)=?2
         ORDER BY e.id DESC LIMIT 1", (task,revision), |row| row.get(0)).optional()?)
}

/// Whether the coordinator's explicit escalation applies to this worker dispatch.
/// A failed worker, quality retry or later review round does not select a route.
/// - this node (or, for a review fix `_fix_<n>_<node>`, the node it fixes) failed
///   its own work since the task was last reopened; a failure that names another
///   role's work, an owner decision or missing access is not the model's, nor is one
///   the infrastructure caused (an infrastructure failure class, or a sandbox that
///   could not be prepared: [`infrastructure_failure_sql`]);
/// - a quality retry of this node in this revision (not a retry of an
///   infrastructure class, [`super::loop_guard::INFRASTRUCTURE_CLASSES`], nor a
///   route, authorization, owner-wait or obstacle retry);
/// - the fix of a second or later review cycle (the previous fix was rejected);
/// - the plan revision accepted right after a ladder rung that escalates routes.
/// A retry after an infrastructure failure (a lost session, a restart) is not one.
pub fn node_escalated(db: &Connection, task: &str, node: &str, revision: i64) -> CoreResult<bool> {
    if coordinator_strategy_for_revision(db, task, revision)?.as_deref() != Some("escalate_route") {
        return Ok(false);
    }
    let (cycle, base) = match node.strip_prefix("_fix_").and_then(|r| r.split_once('_')) {
        Some((n, base)) => (n.parse::<i64>().unwrap_or(1), base),
        None => (0, node),
    };
    // The coordinator deliberately kept the existing routes for these exact
    // fixes. A later repair in the same revision has its own routing decision.
    if cycle > 0
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.fixes') f
         WHERE e.task_id=?1 AND e.type='TARGETED_REVIEW_REPAIR_ASSIGNED'
           AND json_extract(e.payload_json,'$.revision')=?2 AND f.value=?3)",
            (task, revision, node),
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    if cycle >= 2 {
        return Ok(true);
    }
    let failed: bool = db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM runtime_events f JOIN runtime_events c
            ON c.task_id=f.task_id AND c.type='ASSIGNMENT_CREATED'
           AND json_extract(c.payload_json,'$.assignment_ref')=json_extract(f.payload_json,'$.assignment_ref')
         WHERE f.task_id=?1 AND f.type='WORKER_FAILED'
           AND json_extract(f.payload_json,'$.coordinator_recovery') IS NOT 1
           AND json_extract(c.payload_json,'$.node') IN (?2,?3)
           AND NOT {not_the_models}
           AND NOT {infra_failure}
           AND f.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
            infra_failure = infrastructure_failure_sql(),
            not_the_models = dead_end_not_the_models_sql()
        ),
        (task, node, base),
        |r| r.get(0),
    )?;
    if failed {
        return Ok(true);
    }
    // A quality retry of this node in this revision (any retry that is not an
    // infrastructure, route, authorization, owner-wait or obstacle retry).
    let retried: bool = db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='ASSIGNMENT_RETRIED'
           AND json_extract(payload_json,'$.node') IN (?2,?3) AND json_extract(payload_json,'$.revision')=?4
           AND coalesce(json_extract(payload_json,'$.failure_class'),'') NOT IN ({infra})
           AND coalesce(json_extract(payload_json,'$.route_failure'),0)!=1
           AND coalesce(json_extract(payload_json,'$.owner_wait_continuation'),0)!=1
           AND coalesce(json_extract(payload_json,'$.obstacle_retry'),0)!=1)",
            infra = super::loop_guard::infrastructure_sql()
        ),
        (task, node, base, revision),
        |r| r.get(0),
    )?;
    if retried {
        return Ok(true);
    }
    // The first plan revision whose execution began after the latest escalating rung.
    let after_rung: Option<i64> = db
        .query_row(
            "SELECT json_extract(b.payload_json,'$.revision') FROM runtime_events b
             WHERE b.task_id=?1 AND b.type='EXECUTION_BASELINE' AND b.id>(
               SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_RESUMED'
                 AND json_extract(payload_json,'$.evidence.strategy_owner')='coordinator'
                 AND json_extract(payload_json,'$.evidence.strategy')='escalate_route'
                 AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))
             ORDER BY b.id LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(after_rung == Some(revision))
}

/// The engine an escalated dispatch of `node` (or, failing that, of the same `role`)
/// should move away from: the newest recorded route of that node or role in any plan
/// revision. A fresh plan reuses node ids or roles, so the failed attempt's engine is
/// known even when this revision has no earlier dispatch.
pub fn escalation_engine(
    db: &Connection,
    task: &str,
    node: &str,
    role: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.engine') FROM runtime_events WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED'
             AND (json_extract(payload_json,'$.node')=? OR json_extract(payload_json,'$.decision.role')=?)
             ORDER BY id DESC LIMIT 1",
            (task, node, role),
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

pub fn held(db: &Connection, task: &str) -> CoreResult<bool> {
    let held: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=? AND state='RECOVERING' AND blocker IN (?,?))",
        (task, PENDING, PAUSED), |r| r.get(0),
    )?;
    // A continuation whose loop question the owner answered is still the runtime's.
    Ok(held || loop_answered(db, task)?.is_some())
}

pub fn projection(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    if !enabled(db, task)? && count(db, task)? == 0 && !held(db, task)? {
        return Ok(None);
    }
    let last = latest(db, task, "AUTOMATIC_CONTINUATION")?;
    let strategy = last.as_ref().map(|(_, v)| v["strategy"].clone());
    let paused: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=? AND state='RECOVERING' AND blocker=?)",
        (task, PAUSED), |r| r.get(0),
    )?;
    let pause = if paused {
        latest(db, task, "AUTOMATIC_PAUSED")?.map(|(id, v)| {
            json!({
                "eventId":id.to_string(),"kind":v["pause_kind"],"reason":owner_reason(&v)
            })
        })
    } else {
        None
    };
    let reason = match &last {
        Some((id, evidence))
            if matches!(
                evidence["reason"].as_str(),
                Some("session_already_provisioned" | "native_shutdown_unconfirmed")
            ) && !paused
                && held(db, task)?
                && latest(db, task, "NATIVE_EXIT_RECHECK_TIMEOUT")?
                    .is_some_and(|(_, v)| v["continuation_event"] == *id)
                && has_live_processes(db, task)? =>
        {
            json!("native_exit_recheck_timeout")
        }
        Some((id, evidence))
            if !paused && evidence["strategy"] == TECHNICAL_CONSULTATION && held(db, task)? =>
        {
            let status = technical::status(db, task, *id)?;
            json!(if status["last_reason"].is_string() {
                "technical_consultation_unavailable"
            } else {
                "technical_consultation_pending"
            })
        }
        _ => last.map_or(Value::Null, |(_, evidence)| evidence["reason"].clone()),
    };
    Ok(Some(json!({
        "policy":POLICY, "continuationCount":count(db, task)?,
        "lastContinuationReason":reason, "pause":pause,
        "strategy":strategy,
    })))
}

/// A consultation selected by the coordinator in a technical recovery turn.
/// An old runtime-only suggestion does not authorize an assignment.
pub(super) fn consultation(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<(i64, Value)>> {
    let Some((id, request)) = latest(db, task, "AUTOMATIC_CONSULTATION_REQUESTED")? else {
        return Ok(None);
    };
    if request["revision"] != revision
        || super::plan::consultation_consumed(db, task, id, revision)?
    {
        return Ok(None);
    }
    let stop = request["continuation_event"]
        .as_i64()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let raw: String = db
        .query_row(
            "SELECT payload_json FROM runtime_events
         WHERE task_id=? AND id=? AND id<? AND type='AUTOMATIC_CONTINUATION'
         AND json_extract(payload_json,'$.strategy')='consult'
         AND json_extract(payload_json,'$.revision')=?",
            (task, stop, id, revision),
            |r| r.get(0),
        )
        .optional()?
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let evidence: Value = serde_json::from_str(&raw)?;
    if evidence["strategy_owner"] != "coordinator" {
        return Ok(None);
    }
    let selected_request: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.request')
             FROM runtime_events WHERE task_id=?1 AND id<?2
             AND type='COORDINATOR_RECOVERY_STRATEGY_SELECTED'
             AND json_extract(payload_json,'$.revision')=?3
             AND json_extract(payload_json,'$.continuation_event')=?4
             AND json_extract(payload_json,'$.strategy')='consult'
             ORDER BY id DESC LIMIT 1",
            (
                task,
                stop,
                revision,
                evidence["consultation_event"].as_i64(),
            ),
            |r| r.get(0),
        )
        .optional()?;
    let Some(selected_request) = selected_request else {
        return Ok(None);
    };
    if crate::channels::technical_recovery_strategy(db, task, &selected_request)?.as_deref()
        != Some("consult")
    {
        return Ok(None);
    }
    let reports: Vec<_> = evidence["reports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["reportId"].as_str())
        .take(16)
        .collect();
    Ok(Some((
        id,
        json!({"operation":"escalation_request", "revision":request["revision"], "automatic":true,
        "proposal":{"question":"What should the coordinator change so that the task finishes, given the recorded failures and the approaches already tried, without waiving review, checks or permissions?",
            "reason":format!("Automatic continuation {}: {} (runtime event {stop}; evidence {})",
                request["count"].as_i64().unwrap_or(evidence["count"].as_i64().unwrap_or(0)),
                request["reason"], evidence["events"]), "report_ids":reports}}),
    )))
}

/// A coordinator cannot turn a failed or unobserved mandatory check into a
/// passing result by omitting it from a repair plan or verification revision.
pub(super) fn require_failed_checks(
    db: &Connection,
    task: &str,
    proposed: &Value,
) -> CoreResult<()> {
    let proposed = proposed.as_array().cloned().unwrap_or_default();
    if owed_failed_checks(db, task)?
        .iter()
        .any(|argv| !proposed.contains(argv))
    {
        return crate::error::refuse("automatic_required_check_missing");
    }
    Ok(())
}

/// The commands of recorded verification failures the owner has not accepted as
/// disclosed unverified limits (empty when the automatic policy is not bound). A plan
/// that replaces the failed work keeps them (see `plan::required_verification`).
pub(super) fn owed_failed_checks(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    if !enabled(db, task)? {
        return Ok(Vec::new());
    }
    let accepted = owner_accepted_commands(db, task)?;
    // Failures from before an explicit owner rework belong to the closed cycle.
    let since = crate::workspace::control::owner_rework_event(db, task)?.unwrap_or(0);
    let mut stmt = db.prepare(
        "SELECT c.value FROM runtime_events e, json_each(e.payload_json,'$.commands') c
         WHERE e.task_id=?1 AND e.type='VERIFICATION_FAILED' AND e.id>?2
           AND NOT EXISTS(SELECT 1 FROM runtime_events r, json_each(r.payload_json,'$.retired_verification') retired
              WHERE r.task_id=e.task_id AND r.actor='runtime' AND r.type='OWNER_SCOPE_REDUCTION_APPLIED'
              AND r.id>e.id AND retired.value=c.value)
         ORDER BY e.id, c.key",
    )?;
    let rows = stmt
        .query_map((task, since), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<Value> = Vec::new();
    for raw in rows {
        let argv: Value = serde_json::from_str(&raw)?;
        if !accepted.contains(&argv) && !out.contains(&argv) {
            out.push(argv);
        }
    }
    Ok(out)
}

pub const NO_MODEL_LISTED_FOR_WORK_KIND: &str = "no_model_listed_for_work_kind";
/// How an owner reads [`NO_MODEL_LISTED_FOR_WORK_KIND`] when the blocked work is
/// the mandatory review: no usable model has Review in its preferred work, which
/// only the owner's model settings change. A projection code only; the pause,
/// its strategy and its resume keep the runtime code.
pub const NO_MODEL_LISTED_FOR_REVIEW: &str = "no_model_listed_for_review";

/// The pause reason the owner sees: the recorded code, made specific where the
/// recorded route block names the work kind.
pub(crate) fn owner_reason(paused: &Value) -> Value {
    if paused["reason"] == NO_MODEL_LISTED_FOR_WORK_KIND
        && paused["worker_route"]["work_kind_block"]["work_kind"] == "review"
    {
        return json!(NO_MODEL_LISTED_FOR_REVIEW);
    }
    paused["reason"].clone()
}

/// An Auto task whose coordinator pool has no route the retained holds, the
/// capability requirement and the strategy allow: it pauses on this reason (never
/// on its manual model) and resolves again when the holds change.
pub const AUTO_ROUTE_UNAVAILABLE: &str = "auto_route_unavailable";

pub fn route_blocked(reason: &str) -> bool {
    matches!(
        reason,
        "native_route_authorization_unavailable"
            | "native_task_route_unavailable"
            | AUTO_ROUTE_UNAVAILABLE
            | "no_available_route"
            | NO_MODEL_LISTED_FOR_WORK_KIND
            | "pinned_route_unavailable"
            | "user_requested_route_unavailable"
            | "portable_coordinator_unavailable"
            | "engine_unavailable"
            | "engine_quota_exhausted"
            | "engine_authentication_required"
            | "authorization_required"
            | "connection_unavailable"
            | "native_route_executable_unavailable"
            | MODEL_OUTSIDE_WORKING_HOURS
    )
}

/// A route whose provider or model is outside the owner's working-time window
/// right now: a blocked route like an unavailable one, so the ladders move on.
pub const MODEL_OUTSIDE_WORKING_HOURS: &str = "model_outside_working_hours";

fn evidence(db: &Connection, task: &str, revision: i64, reason: &str) -> CoreResult<Value> {
    let events = db.prepare(
        "SELECT id,type FROM runtime_events WHERE task_id=?1 AND type IN (
          'VERIFICATION_FAILED','NATIVE_DRIVER_STOPPED','NATIVE_SESSION_START_FAILED',
          'NATIVE_WORKER_ROUTE_BLOCKED','REVIEW_RERUN','ASSIGNMENT_RETRIED',
          'NATIVE_RECOVERY_REQUIRED','REPLAN_REQUEST_ACCEPTED','CONSULTATION_REQUIRED',
          'WORKER_FAILED','NATIVE_PROCESS_SETTLED','NATIVE_PROCESS_UNCONFIRMED','WORKER_STOPPED_BY_OWNER',
          'WORKER_STOPPED_BY_COORDINATOR','REVIEW_DEAD_END_ROUTED','REVIEW_NO_PROGRESS','NATIVE_TURN_DEGENERATE',
          'REVIEW_GOAL_NOT_MET')
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_RESUMED'),0)
         ORDER BY id DESC LIMIT 24",
    )?.query_map([task], |r| Ok(json!({"id":r.get::<_, i64>(0)?, "type":r.get::<_, String>(1)?})))?
        .collect::<Result<Vec<_>,_>>()?;
    let reports = db.prepare(
        "SELECT node_id,assignment_ref,json_extract(result_json,'$.report_ref')
         FROM runtime_nodes WHERE task_id=? AND revision=? AND result_json IS NOT NULL ORDER BY rowid",
    )?.query_map((task,revision), |r| Ok(json!({"node":r.get::<_, String>(0)?,
        "assignmentRef":r.get::<_, Option<String>>(1)?, "reportId":r.get::<_, Option<String>>(2)?})))?
        .collect::<Result<Vec<_>,_>>()?;
    let mut details =
        json!({"reason":reason,"revision":revision,"events":events,"reports":reports});
    if reason == "verification_failed" {
        if let Some((id, failure)) = latest(db, task, "VERIFICATION_FAILED")? {
            if failure["revision"] == revision && failure["memory_pressure_reruns"].is_array() {
                if let Some(entry) = super::verification_repair::history(db, task)?
                    .into_iter()
                    .rev()
                    .find(|v| v["verification_event"] == id && v["evidence"].is_array())
                {
                    details["verification_recovery"] = entry;
                }
            }
        }
    }
    if reason == "goal_not_met" {
        if let Some((_, review)) = latest(db, task, "REVIEW_GOAL_NOT_MET")? {
            details["undelivered"] = review["undelivered"].clone();
            // A repeated delivery gap calls for a different strategy. Keep it
            // separate from verification's no_progress decision.
            let repeated = &review["no_progress"];
            if review["revision"] == revision
                && repeated["rule"] == "same_undelivered_outcomes"
                && repeated["since"]
                    == super::loop_guard::window_start(
                        db,
                        task,
                        &super::loop_guard::key("stop", "", reason),
                        false,
                    )?
            {
                details["strategy_change_required"] = repeated.clone();
            }
        }
    }
    let worker: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='NATIVE_WORKER_ROUTE_BLOCKED'
            AND json_extract(payload_json,'$.revision')=?2 AND json_extract(payload_json,'$.reason')=?3
            AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_RESUMED'),0)
         ORDER BY id DESC LIMIT 1",
        (task,revision,reason), |r| r.get(0),
    ).optional()?;
    if let Some(worker) = worker {
        details["worker_route"] = serde_json::from_str(&worker)?;
    }
    if reason == "engine_authentication_required" {
        let auth = db.query_row(
            "SELECT id,json_extract(payload_json,'$.connection'),created_at
             FROM runtime_events WHERE task_id=?1 AND type='NATIVE_AUTOMATIC_AUTH_BLOCKED'
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_RESUMED'),0)
             ORDER BY id DESC LIMIT 1",
            [task], |r| Ok(json!({"event":r.get::<_, i64>(0)?,
                "connection":r.get::<_, String>(1)?, "at":r.get::<_, String>(2)?})),
        ).optional()?;
        details["authentication"] = json!(auth);
    }
    Ok(details)
}

/// An item the reviewer reported it cannot reach with its tools (`tool_unavailable`)
/// in at least two dead-end reviews since the owner last renewed the budget, steered
/// the task or reopened it, while the newest dead end still names it. A resumed
/// continuation does not reset the count: every repeat passes through one. It is
/// evidence for the coordinator. Items compare by their name before any
/// ` (` or `: ` detail.
pub fn repeated_review_dead_end(db: &Connection, task: &str) -> CoreResult<Option<(String, i64)>> {
    let since: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
         AND type IN ('AUTOMATIC_CAP_RENEWED','USER_STEERING','TASK_REOPENED')",
        [task],
        |r| r.get(0),
    )?;
    let ends = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_DEAD_END_ROUTED'
             AND id>? AND json_valid(payload_json) ORDER BY id DESC LIMIT 64",
        )?
        .query_map((task, since), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or(Value::Null))
        .collect::<Vec<_>>();
    Ok(repeated_review_dead_end_payloads(&ends))
}

pub(crate) fn repeated_review_dead_end_payloads(ends: &[Value]) -> Option<(String, i64)> {
    let unreachable = |event: &Value| -> Vec<String> {
        event["blocked"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["blocker"] == "tool_unavailable")
            .filter_map(|b| b["item"].as_str().map(dead_end_item))
            .filter(|item| !item.is_empty())
            .collect()
    };
    let Some(newest) = ends.first() else {
        return None;
    };
    for item in unreachable(newest) {
        let count = ends
            .iter()
            .filter(|e| {
                unreachable(e)
                    .iter()
                    .any(|i| i.to_lowercase() == item.to_lowercase())
            })
            .count() as i64;
        if count >= 2 {
            return Some((item, count));
        }
    }
    None
}
/// A dead-end item's name without the reviewer's detail: `change_set (host could not …)`
/// and `change_set: changed paths …` both name `change_set`.
fn dead_end_item(item: &str) -> String {
    let end = [item.find(" ("), item.find(": ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(item.len());
    item[..end].trim().chars().take(160).collect()
}

/// Sightings of one infrastructure interruption (same reason and class, no real
/// progress in between) after which the runtime stops relaunching at once and waits
/// without model calls (`AUTOMATIC_PAUSED {pause_kind: infrastructure}`).
const INFRA_LOOP: i64 = 3;
/// The sixth coordinator interruption series asks the owner instead of cooling down.
const COORDINATOR_INTERRUPTION_SERIES_LIMIT: i64 = 6;
const COORDINATOR_TURN_INTERRUPTED: &str = "native_turn_outcome_unknown";
/// The pause kind of an infrastructure loop the runtime waits out by itself.
pub const INFRASTRUCTURE_PAUSE: &str = "infrastructure";
pub const INVALID_SESSION_LAUNCH: &str = "native_session_launch_invalid";
/// Model-facing note of a continuation that takes no rung: the attempt was
/// interrupted by the infrastructure, the host or the owner, not by the work.
const INFRA_NOTE: &str = "The previous attempt was interrupted by the infrastructure, the host or the owner (recorded below), not by the work. Continue on the same approach; do not change a plan only because of the interruption.";

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The first event of the current attempt: the newest resumed continuation, accepted
/// plan, reopening or steering.
fn attempt_start(db: &Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
           AND type IN ('AUTOMATIC_RESUMED','PLAN_ACCEPTED','TASK_REOPENED','USER_STEERING')",
        [task],
        |r| r.get(0),
    )?)
}

/// SQL predicate on a `WORKER_FAILED` event `f`: the failure names a dead end that is
/// not the model's own shortfall, so it does not advance the route ladder. A blocker
/// the runtime derived itself (`blocker.derived`: the turn ended without finishing,
/// checks left unresolved, the checkout changed) is never one, whatever kind it was
/// recorded under. `owner_decision` and `missing_access` are the worker's claims the
/// owner or access route answers; `other_role_work` counts only once the runtime bound
/// it to a coordinator handoff (`HANDOFF_COORDINATOR_REQUIRED` for the same
/// assignment), so a claim alone cannot take a failed attempt off the ladder.
pub(crate) fn dead_end_not_the_models_sql() -> &'static str {
    "(json_extract(f.payload_json,'$.result.blocker.derived') IS NULL AND (
        coalesce(json_extract(f.payload_json,'$.result.blocker.kind'),'') IN ('owner_decision','missing_access')
        OR json_extract(f.payload_json,'$.result.blocker.kind')='other_role_work' AND EXISTS(
            SELECT 1 FROM runtime_events h WHERE h.task_id=f.task_id AND h.type='HANDOFF_COORDINATOR_REQUIRED'
              AND json_extract(h.payload_json,'$.assignment_ref')=json_extract(f.payload_json,'$.assignment_ref'))))"
}

/// SQL predicate on a `WORKER_FAILED` event `f`: the failure is the infrastructure's,
/// not the model's. Either it carries an infrastructure failure class, or the worker
/// named its tools unreachable (`tool_unavailable`) while the command sandbox could
/// not be prepared: its blocker names `sandbox_unavailable` or
/// `git_context_unavailable`, or a command receipt of its assignment records a
/// sandbox cause (`sandbox_unavailable:…`, `native_command_sandbox_unavailable`).
pub(crate) fn infrastructure_failure_sql() -> String {
    let infra = super::loop_guard::infrastructure_sql();
    format!(
        "(coalesce(json_extract(f.payload_json,'$.failure_class'),'') IN ({infra})
          OR json_extract(f.payload_json,'$.result.blocker.kind')='tool_unavailable' AND (
            lower(coalesce(json_extract(f.payload_json,'$.result.blocker.detail'),'')) LIKE '%sandbox_unavailable%'
            OR lower(coalesce(json_extract(f.payload_json,'$.result.blocker.detail'),'')) LIKE '%git_context_unavailable%'
            OR EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=f.task_id AND s.type='NATIVE_COMMAND_FINISHED'
                 AND s.id<f.id
                 AND s.id>coalesce((SELECT max(c2.id) FROM runtime_events c2 WHERE c2.task_id=f.task_id
                     AND c2.type='ASSIGNMENT_CREATED' AND c2.id<f.id
                     AND json_extract(c2.payload_json,'$.assignment_ref')=json_extract(f.payload_json,'$.assignment_ref')),f.id)
                 AND (coalesce(json_extract(s.payload_json,'$.receipt.observation.cause'),'') LIKE 'sandbox_unavailable%'
                      OR json_extract(s.payload_json,'$.receipt.observation.failure')='native_command_sandbox_unavailable'))))"
    )
}

/// Stop reasons that are verdicts about the work (a check, a review, a worker's own
/// result, the coordinator's progress). An owner pause during the attempt does not
/// explain them.
fn work_verdict(reason: &str) -> bool {
    reason.starts_with("review_")
        || reason.starts_with("verification_")
        || reason.starts_with("completion_")
        || reason.starts_with("unresolved_")
        || matches!(
            reason,
            "worker_failed"
                | COORDINATOR_NO_PROGRESS
                | "native_turn_degenerate"
                | obstacles::OWNER_DECISION_STOP
        )
}

/// The infrastructure class of a stop the model did not cause, if it is one
/// ([`super::loop_guard::INFRASTRUCTURE_CLASSES`]): an unknown or unconfirmed effect,
/// a service restart or interrupted turn, the owner's pause or stop, a session the
/// engine could not start, a retry limit reached only by infrastructure retries, a
/// worker failure the sandbox caused, or a verification whose every failing command
/// failed for its environment (no complete output, a timeout, exit 126 or 127). Such
/// a stop never takes a rung of the ladder.
pub(super) fn infrastructure_stop(
    db: &Connection,
    task: &str,
    revision: i64,
    reason: &str,
) -> CoreResult<Option<&'static str>> {
    let attempt = attempt_start(db, task)?;
    let owner_paused: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='OWNER_TASK_PAUSED' AND id>?
           AND coalesce(json_extract(payload_json,'$.initiator'),'owner')='owner')",
        (task, attempt),
        |r| r.get(0),
    )?;
    let interrupted = if owner_paused {
        "owner_paused"
    } else {
        "runtime_restart"
    };
    if reason.ends_with("outcome_unknown")
        || reason.ends_with("unconfirmed")
        || matches!(
            reason,
            "native_process_exit_settled"
                | "session_already_provisioned"
                | "native_service_interrupted"
                | "native_recovery_failed"
                | "native_host_closed"
        )
    {
        return Ok(Some(interrupted));
    }
    Ok(match reason {
        "worker_stopped_by_owner" => Some("owner_paused"),
        INVALID_SESSION_LAUNCH => Some("invalid_launch_arguments"),
        "supervisor_spawn_failed" | "native_session_start_failed" => Some("engine_failure"),
        "worker_retry_limit" => retry_limit_class(db, task, revision)?,
        "worker_failed" => {
            let sql = format!(
                "SELECT count(*),coalesce(sum(CASE WHEN {} THEN 1 ELSE 0 END),0) FROM runtime_events f
                 WHERE f.task_id=? AND f.type='WORKER_FAILED' AND f.id>?",
                infrastructure_failure_sql()
            );
            let (all, infra): (i64, i64) =
                db.query_row(&sql, (task, attempt), |r| Ok((r.get(0)?, r.get(1)?)))?;
            (all > 0 && all == infra).then_some("sandbox_unavailable")
        }
        "verification_failed" => verifier_environment(db, task)?.then_some("verifier_environment"),
        other if owner_paused && !work_verdict(other) => Some("owner_paused"),
        _ => None,
    })
}

/// A retry limit reached only by infrastructure or route retries in this revision (no
/// node had two quality retries): the class of the newest retry.
fn retry_limit_class(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<&'static str>> {
    let infra = super::loop_guard::infrastructure_sql();
    let quality: bool = db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
               AND json_extract(payload_json,'$.revision')=?
               AND coalesce(json_extract(payload_json,'$.failure_class'),'') NOT IN ({infra})
               AND coalesce(json_extract(payload_json,'$.route_failure'),0)!=1
               AND coalesce(json_extract(payload_json,'$.owner_wait_continuation'),0)!=1
               AND coalesce(json_extract(payload_json,'$.obstacle_retry'),0)!=1
             GROUP BY json_extract(payload_json,'$.node') HAVING count(*)>=2)"
        ),
        (task, revision),
        |r| r.get(0),
    )?;
    if quality {
        return Ok(None);
    }
    let newest: Option<(Option<String>, bool)> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.failure_class'),coalesce(json_extract(payload_json,'$.route_failure'),0)=1
             FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.revision')=?
             ORDER BY id DESC LIMIT 1",
            (task, revision),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match newest {
        Some((_, true)) => Some("capacity_unavailable"),
        Some((Some(class), false)) => super::loop_guard::INFRASTRUCTURE_CLASSES
            .iter()
            .find(|c| **c == class)
            .copied(),
        _ => None,
    })
}

/// The newest failed verification failed only for its environment: every failing
/// command has no complete output (a timeout, output not captured), or exited 126 or
/// 127 (not executable, not found on the verifier's path).
fn verifier_environment(db: &Connection, task: &str) -> CoreResult<bool> {
    let Some((_, failed)) = latest(db, task, "VERIFICATION_FAILED")? else {
        return Ok(false);
    };
    let failing: Vec<&Value> = failed["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| !(c["complete"] == true && c["exit_code"] == 0))
        .collect();
    Ok(!failing.is_empty()
        && failing.iter().all(|c| {
            c["complete"] != true
                || matches!(c["exit_code"].as_i64(), Some(126 | 127))
                || c["failure"]
                    .as_str()
                    .is_some_and(|f| f.contains("timeout") || f.contains("timed_out"))
        }))
}

/// The newest review dead end of `revision` (or, failing that, of the attempt).
fn dead_end_event(db: &Connection, task: &str, revision: i64) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='REVIEW_DEAD_END_ROUTED'
               AND (json_extract(payload_json,'$.revision')=?2 OR id>?3)
             ORDER BY (json_extract(payload_json,'$.revision')=?2) DESC, id DESC LIMIT 1",
            (task, revision, attempt_start(db, task)?),
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
}

/// Reviewers can report a missing capability, but only the configured channel
/// can identify the route that actually ran. Neither is proof of target access.
fn review_evidence_gap(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    reason: &str,
    detail: &str,
) -> CoreResult<Value> {
    let source: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT assignment_ref,result_json FROM runtime_nodes
         WHERE task_id=? AND revision=? AND node_id=? AND stage='review'",
            (task, revision, node),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (assignment, raw) = source.unwrap_or_default();
    let result: Value = serde_json::from_str(raw.as_deref().unwrap_or("null"))?;
    let mut gaps = Vec::new();
    if reason == "review_incomplete" {
        if let Some(event) = dead_end_event(db, task, revision)?
            .filter(|event| event["revision"] == revision && event["review"] == node)
        {
            for gap in blocked_items(&event) {
                if gap.get("private_handoff_excluded").is_none()
                    && matches!(
                        gap["blocker"].as_str(),
                        Some("missing_access" | "tool_unavailable" | "other_role_work")
                    )
                {
                    gaps.push(gap);
                }
            }
        }
    }
    if gaps.is_empty() {
        gaps.push(
            json!({"item":result["blocker"]["capability"],"blocker":result["blocker"]["kind"],
            "reason":detail}),
        );
    }
    let route: Option<String> = db.query_row(
        "SELECT json_object('engine',json_extract(e.payload_json,'$.engine'),
                  'model',json_extract(e.payload_json,'$.model'),
                  'profile',json_extract(e.payload_json,'$.profile'),
                  'read_only',json(e.payload_json -> '$.review_read_only'),
                  'access_mode',(SELECT json_extract(a.payload_json,'$.access')
                   FROM runtime_events a WHERE a.task_id=e.task_id AND a.type='NATIVE_ACCESS_MODE_CONFIRMED'
                     AND a.actor='runtime' AND a.id<e.id AND json_extract(a.payload_json,'$.channel_id')=c.channel_id
                   ORDER BY a.id DESC LIMIT 1),
                  'external_servers',(SELECT json_extract(m.payload_json,'$.servers')
                   FROM runtime_events m WHERE m.task_id=e.task_id AND m.type='NATIVE_EXTERNAL_MCP_OFFERED'
                     AND m.actor='runtime' AND m.id<e.id AND json_extract(m.payload_json,'$.channel_id')=c.channel_id
                   ORDER BY m.id DESC LIMIT 1),
                  'gateway_tools',json_extract(e.payload_json,'$.review_gateway_tools'))
         FROM trusted_channels c JOIN runtime_events e ON e.task_id=c.task_id
           AND e.type='NATIVE_SESSION_CONFIGURED' AND e.actor='runtime' AND json_valid(e.payload_json)
           AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
           AND json_extract(e.payload_json,'$.assignment')=c.assignment_id
         WHERE c.task_id=? AND c.assignment_id=? AND c.role='worker'
         ORDER BY e.id DESC LIMIT 1",
        (task, assignment.as_deref()), |row| row.get(0),
    ).optional()?;
    let route: Value = serde_json::from_str(route.as_deref().unwrap_or("null"))?;
    Ok(
        json!({"revision":revision,"review":node,"assignment_ref":assignment,
        "report_ref":result["report_ref"],"gaps":gaps,"observed_route":route,
        "target_access":"unconfirmed","independent_review_required":true}),
    )
}

fn blocked_items(event: &Value) -> Vec<Value> {
    event["blocked"].as_array().cloned().unwrap_or_default()
}

/// The fingerprint of a stop: its reason, its classification detail, the items that
/// block it (review dead ends by item name), the failed checks (argv and exit code)
/// and the failed workers (node and blocker kind), normalized by the loop guard. The
/// checkout digest and the revision are left out: they change on every attempt.
/// Returns the failed node (diagnostic), the subject and the normalized items.
fn stop_fingerprint(
    db: &Connection,
    task: &str,
    revision: i64,
    reason: &str,
    detail: &str,
) -> CoreResult<(String, String, Vec<String>)> {
    let mut parts = vec![reason.to_owned()];
    if !detail.is_empty() && detail != reason {
        parts.push(detail.to_owned());
    }
    let mut node = String::new();
    let mut items = Vec::new();
    match reason {
        "review_incomplete" => {
            if let Some(event) = dead_end_event(db, task, revision)? {
                let names: Vec<String> = blocked_items(&event)
                    .iter()
                    .filter_map(|b| b["item"].as_str().map(dead_end_item))
                    .collect();
                items =
                    super::loop_guard::items(&names.iter().map(String::as_str).collect::<Vec<_>>());
                node = "review".into();
            }
        }
        "verification_failed" => {
            if let Some((_, failed)) = latest(db, task, "VERIFICATION_FAILED")? {
                // Each failing check with the scenario that failed inside it (the
                // failing test and a stable marker): another test of the same command
                // is another failure, the same test with another process id is not.
                items = super::diagnosis::failure_items(&failed);
            }
        }
        "worker_failed" => {
            let rows = db
                .prepare(
                    "SELECT coalesce(n.node_id,''),coalesce(json_extract(f.payload_json,'$.result.blocker.kind'),'')
                     FROM runtime_events f LEFT JOIN runtime_nodes n
                       ON n.task_id=f.task_id AND n.assignment_ref=json_extract(f.payload_json,'$.assignment_ref')
                     WHERE f.task_id=? AND f.type='WORKER_FAILED' AND f.id>? ORDER BY f.id",
                )?
                .query_map((task, attempt_start(db, task)?), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut failed: Vec<String> = rows
                .iter()
                .map(|(n, k)| format!("{}:{k}", super::loop_guard::node_base(n)))
                .collect();
            failed.sort();
            failed.dedup();
            node = rows.first().map(|(n, _)| n.clone()).unwrap_or_default();
            items = failed;
        }
        super::review::FINDINGS_DECISION => {
            node = "review".into();
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE task_id=? AND revision=?
                   AND stage='review' AND status='completed' ORDER BY rowid DESC LIMIT 1",
                (task, revision),
                |row| row.get(0),
            )?;
            parts.push(super::review::findings_key(&serde_json::from_str(&raw)?));
        }
        r if r.starts_with("review_") => node = "review".into(),
        _ => {}
    }
    if !items.is_empty() {
        parts.push(items.join(", "));
    }
    Ok((node, parts.join(" | "), items))
}

/// Evidence that the same set of outcomes was judged undelivered earlier in the
/// current owner window.  Accepting another plan is deliberately not a reset:
/// a plan revision is an input to the coordinator, not proof that any missing
/// outcome moved.  The owner-window boundary comes from the loop guard, so an
/// owner answer, steering message or reopen can explicitly provide new input.
/// The returned value is runtime evidence only; it grants no delivery credit.
pub(crate) fn repeated_goal_not_met(
    db: &Connection,
    task: &str,
    undelivered: &[Value],
) -> CoreResult<Option<Value>> {
    repeated_goal_before(db, task, undelivered, i64::MAX)
}

fn repeated_goal_before(
    db: &Connection,
    task: &str,
    undelivered: &[Value],
    before: i64,
) -> CoreResult<Option<Value>> {
    let key = super::loop_guard::key("stop", "", "goal_not_met");
    let since = super::loop_guard::window_start(db, task, &key, false)?;
    let mut ids: Vec<String> = undelivered
        .iter()
        .filter_map(|outcome| outcome["id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(None);
    }
    let mut statement = db.prepare(
        "SELECT id,payload_json FROM runtime_events
         WHERE task_id=?1 AND type='REVIEW_GOAL_NOT_MET' AND id>?2 AND id<?3
         ORDER BY id DESC",
    )?;
    let mut rows = statement.query((task, since, before))?;
    while let Some(row) = rows.next()? {
        let event: i64 = row.get(0)?;
        let raw: String = row.get(1)?;
        let payload: Value = serde_json::from_str(&raw)?;
        let mut previous: Vec<String> = payload["undelivered"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|outcome| outcome["id"].as_str().map(str::to_owned))
            .collect();
        previous.sort();
        previous.dedup();
        if previous == ids {
            return Ok(Some(json!({
                "rule":"same_undelivered_outcomes",
                "prior_event":event,
                "outcome_ids":ids,
                "since":since,
            })));
        }
    }
    Ok(None)
}

/// The routes of the stopped revision cannot change on `escalate_route`: every worker
/// of the revision already ran escalated, or had a single candidate route.
fn routes_unchanged(db: &Connection, task: &str, revision: i64) -> CoreResult<bool> {
    let (all, fixed): (i64, i64) = db.query_row(
        "SELECT count(*),coalesce(sum(CASE WHEN json_extract(payload_json,'$.decision.escalated')=1
                 OR coalesce(json_array_length(payload_json,'$.decision.candidates'),0)<=1 THEN 1 ELSE 0 END),0)
         FROM runtime_events WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED' AND json_extract(payload_json,'$.revision')=?",
        (task, revision),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(all > 0 && all == fixed)
}

fn loop_json(history: &super::loop_guard::History, kind: &str) -> Value {
    json!({"key":history.key,"kind":kind,"count":history.count,"rungs_used":history.rungs_used,
        "breaks":history.breaks,"history":history.events})
}

/// A completed INCOMPLETE review of `revision` (not a sprint plan review) on a task in
/// REVIEWING: its dead ends can be disclosed as limits. Returns the review node.
fn disclosable_review(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<(String, Value)>> {
    let state: String = db.query_row(
        "SELECT state FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if state != TaskState::Reviewing.as_str() {
        return Ok(None);
    }
    let row: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT node_id,status,result_json FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='review' ORDER BY rowid DESC LIMIT 1",
            (task, revision),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((node, status, Some(raw))) = row else {
        return Ok(None);
    };
    let result: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if status != "completed"
        || result["verdict"] != "INCOMPLETE"
        || result["review_binding"] == super::review::UNSTABLE_HANDOFF
        || super::sprint_planning::is_plan_review(&node)
    {
        return Ok(None);
    }
    Ok(Some((node, result)))
}

/// Disclose a review's dead ends as `unverified` runtime limits on its result
/// (`review_limit_disclosed`, `REVIEW_LIMIT_DISCLOSED`) and continue to verification.
/// The review is not waived: everything it could read was reviewed, and the final
/// result must disclose every limit.
fn disclose_review_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: (String, Value),
    blocked: &[Value],
    key: &str,
    why: &str,
) -> CoreResult<Vec<Value>> {
    let (node, mut result) = review;
    let limits: Vec<Value> = blocked
        .iter()
        .map(|b| {
            let item: String = b["item"].as_str().unwrap_or("an item").chars().take(200).collect();
            let reason: String = b["reason"].as_str().unwrap_or("").chars().take(400).collect();
            let detail = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
            let blocker = match b["blocker"].as_str() {
                Some("owner_decision") => format!(
                    "The owner already decided that {item} is not reviewed{detail}; it is not covered by the review."
                ),
                Some("tool_unavailable") => format!(
                    "The reviewer's tools could not reach {item}{detail}; it is not covered by the review."
                ),
                _ => format!(
                    "The review could not cover {item}{detail}, and every strategy of the runtime's ladder met the same dead end; it is not covered by the review."
                ),
            };
            json!({"name":format!("Review did not cover {item}"),"outcome":"unverified",
                "blocker":blocker,"source":"runtime"})
        })
        .collect();
    match result["checks"].as_array_mut() {
        Some(checks) => checks.extend(limits.iter().cloned()),
        None => result["checks"] = json!(limits),
    }
    result["review_limit_disclosed"] = json!(true);
    // Reached only on the owner's own answer about these items.
    result["review_limit_owner_authorized"] = json!(true);
    db.execute(
        "UPDATE runtime_nodes SET result_json=? WHERE task_id=? AND revision=? AND node_id=?",
        (result.to_string(), task, revision, &node),
    )?;
    event_tx(
        db,
        task,
        "REVIEW_LIMIT_DISCLOSED",
        json!({"review":node,"revision":revision,"report_ref":result["report_ref"],"limits":limits,
            "loop_key":key,"reason":why}),
    )?;
    super::completion::verification_ready_tx(db, task, revision)?;
    Ok(limits)
}

/// A retry stop cannot discard a wait that is still owned by a live or unknown
/// session. The driver follows this blocker until the wait clears.
pub const RETRY_LIMIT_WAIT: &str = "worker_retry_limit_waiting_for_delivery";

pub fn retry_limit_waiting(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=? AND blocker=?
          AND state IN ('EXECUTING','REVIEWING'))",
        (task, RETRY_LIMIT_WAIT),
        |row| row.get(0),
    )?)
}

const DEFERRED_TECHNICAL_STOP: &str = "TECHNICAL_STOP_DEFERRED";

fn deferred_stop(db: &Connection, task: &str) -> CoreResult<Option<(i64, Value)>> {
    let Some((id, evidence)) = latest(db, task, DEFERRED_TECHNICAL_STOP)? else {
        return Ok(None);
    };
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks t JOIN task_owners o USING(task_id)
             WHERE t.task_id=?1 AND t.state=?2 AND t.revision=?3 AND o.epoch=?4
             AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=t.task_id AND e.id>?5
                 AND ((e.type='TASK_STATE_CHANGED' AND json_extract(e.payload_json,'$.previous')
                     IS NOT json_extract(e.payload_json,'$.state')) OR (e.type='TECHNICAL_STOP_RECHECKED'
                     AND json_extract(e.payload_json,'$.deferred_event')=?5))))",
        (task, evidence["state"].as_str(), evidence["revision"].as_i64(),
            evidence["owner_epoch"].as_i64(), id),
        |row| row.get(0),
    )?;
    Ok(current.then_some((id, evidence)))
}

pub fn deferred_technical_stop(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(deferred_stop(db, task)?.is_some())
}

/// Recheck the exact deferred observation when its peers and waits settle.
/// The revision and ownership fence prevents carrying the old stop into a new plan.
pub fn resume_deferred_stop_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let Some((id, evidence)) = deferred_stop(db, task)? else {
        return Ok(false);
    };
    use crate::workspace::worktrees::assignments;
    if has_live_processes(db, task)?
        || waits::holds_automatic_continuation(db, task)?
        || assignments::required_disposition(db, task)?
        || assignments::has_interrupted_integration(db, task)?
    {
        return Ok(false);
    }
    let reason = evidence["reason"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let review = evidence["review"]
        .as_str()
        .map(|node| (node, &evidence["result"]));
    event_tx(
        db,
        task,
        "TECHNICAL_STOP_RECHECKED",
        json!({"deferred_event":id}),
    )?;
    stop_with_review_tx(db, task, reason, review)?;
    Ok(true)
}

/// Records a stop as a continuation on the strategy ladder and fences the old
/// revision. The runtime resumes its own waits, except when it records a runtime
/// loop question for the owner.
///
/// A work failure requires a scoped coordinator choice. The loop guard
/// bounds retries per fingerprint, including decisions from earlier builds.
/// An infrastructure, host or owner interruption
/// ([`infrastructure_stop`]) takes no rung: it resumes on the current rung, and when
/// the same interruption repeats without progress the runtime waits it out
/// (`pause_kind: infrastructure`). A coordinator turn interruption goes to the
/// consultation instead of taking its sixth cooldown. An owner decision already answered for
/// the same items is not asked again: its items are disclosed instead.
///
/// It does not prove that a child exited: resuming still requires every owned
/// process to be gone, and effects with an unknown outcome are re-verified by the
/// next coordinator ([`settle_unknown_effects_tx`]), never replayed blindly.
pub(super) fn stop_tx(db: &Transaction<'_>, task: &str, reason: &str) -> CoreResult<TaskState> {
    stop_with_review_tx(db, task, reason, None)
}

/// A completed BLOCK is a verdict about the work. Bind the exact result
/// selected by review settlement, including a merged slice, rather than a
/// failed reviewer attempt from elsewhere in the revision.
pub(super) fn blocked_review_tx(
    db: &Transaction<'_>,
    task: &str,
    review: &str,
    result: &Value,
) -> CoreResult<TaskState> {
    stop_with_review_tx(db, task, "review_blocked", Some((review, result)))
}

fn stop_with_review_tx(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
    blocked_review: Option<(&str, &Value)>,
) -> CoreResult<TaskState> {
    use super::loop_guard::{self as guard, Verdict};
    if held(db, task)? {
        return Ok(TaskState::Recovering);
    }
    let (state, revision) = domain::task_tx(db, task)?;
    if state == TaskState::WaitingUser {
        return Ok(state);
    }
    // A failed retry transaction can roll back its wait cleanup. Reconcile the
    // old command delivery in the stop transaction, before it can hold the
    // continuation. The command receipt itself is still a separate resume fence.
    if reason == "worker_retry_limit" {
        waits::retire_terminated_command_deliveries_tx(db, task)?;
    }
    if waits::holds_automatic_continuation(db, task)? {
        // Preserve live waits and real decisions.
        if reason == "worker_retry_limit"
            && matches!(state, TaskState::Executing | TaskState::Reviewing)
            && !retry_limit_waiting(db, task)?
        {
            domain::state_tx(db, task, state, Some(RETRY_LIMIT_WAIT))?;
        }
        return Ok(state);
    }
    if reason != STORAGE_HELD_REASON
        && matches!(state, TaskState::Executing | TaskState::Reviewing)
        && has_live_processes(db, task)?
    {
        if deferred_stop(db, task)?.is_none() {
            let epoch: i64 = db.query_row(
                "SELECT epoch FROM task_owners WHERE task_id=?",
                [task],
                |row| row.get(0),
            )?;
            let mut observed =
                json!({"reason":reason,"state":state,"revision":revision,"owner_epoch":epoch});
            if let Some((review, result)) = blocked_review {
                observed["review"] = json!(review);
                observed["result"] = result.clone();
            }
            event_tx(db, task, DEFERRED_TECHNICAL_STOP, observed)?;
        }
        return Ok(state);
    }
    if reason == "worker_retry_limit" {
        db.execute(
            "UPDATE runtime_tasks SET blocker=NULL WHERE task_id=? AND blocker=?",
            (task, RETRY_LIMIT_WAIT),
        )?;
    }
    if reason == STORAGE_HELD_REASON {
        // A store error inside a runtime transition says nothing about the work and is
        // not a restart: it never takes a rung, never rewinds the task (an approved
        // plan or review stays) and never starts a continuation. The task keeps its
        // state with a technical blocker; the driver already retried the transition.
        db.execute(
            "UPDATE runtime_tasks SET blocker=?,updated_at=? WHERE task_id=?",
            (STORAGE_HELD_BLOCKER, crate::now(), task),
        )?;
        event_tx(
            db,
            task,
            "TASK_TRANSITION_HELD",
            json!({"state":state,"revision":revision,"reason":reason,"blocker":STORAGE_HELD_BLOCKER}),
        )?;
        return Ok(state);
    }
    let mut details = evidence(db, task, revision, reason)?;
    if reason == COORDINATOR_NO_PROGRESS {
        let (since, turns) = coordinator_continuation_window(db, task)?;
        let boundaries = db
            .prepare(
                "SELECT id,json_extract(payload_json,'$.state'),json_extract(payload_json,'$.input_event')
                 FROM runtime_events WHERE task_id=?1 AND type='NATIVE_COORDINATOR_CONTINUED' AND id>?2
                 ORDER BY id DESC LIMIT ?3",
            )?
            .query_map((task, since, COORDINATOR_NO_PROGRESS_LIMIT), |row| {
                Ok(json!({"event":row.get::<_, i64>(0)?,
                    "state":row.get::<_, Option<String>>(1)?,
                    "input_event":row.get::<_, Option<i64>>(2)?}))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        details["coordinator_progress"] = json!({
            "since_event": since,
            "continuations": turns,
            "limit": COORDINATOR_NO_PROGRESS_LIMIT,
            "boundaries": boundaries,
        });
    }
    if let Some((review, result)) = blocked_review {
        if let Some(packet) = super::review::handoff_packet(revision, review, result)? {
            details["review_recovery"] = packet;
        }
    }
    // A replacement pass cannot settle a failed check. Without the Automatic
    // sprint policy, ask for delivery input before allowing any more synthesis.
    if state == TaskState::Reconciling
        && reason == "completion_dropped_failed_check"
        && !enabled(db, task)?
    {
        let key = guard::key("stop", "", reason);
        let history = guard::history(db, task, &key, false)?;
        let mut commands = super::completion::unaccepted_commands(db, task)?;
        commands.extend(super::peer_verification::outstanding(db, task)?);
        let items: Vec<String> = commands
            .iter()
            .filter_map(Value::as_array)
            .map(|argv| {
                argv.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(120)
                    .collect()
            })
            .take(12)
            .collect();
        let ru = domain::task_language_tx(db, task)? == "ru";
        let blocked = if ru {
            "Для завершения задачи требуется подтвердить исходные проверки."
        } else {
            "The original checks still need verification before completion."
        };
        details["undelivered"] = json!(items
            .iter()
            .map(|item| json!({"statement":format!("{blocked} {item}")}))
            .collect::<Vec<_>>());
        db.execute(
            "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
            [task],
        )?;
        return delivery::stage_tx(
            db,
            task,
            &history,
            json!({"reason":reason,"items":items,"blocked":blocked,"details":details}),
        );
    }
    let completion_drift = if reason == "completion_project_revision_changed" {
        super::completion::latest_completion_drift(db, task)?
    } else {
        None
    };
    if let Some(drift) = &completion_drift {
        details["completion_drift"] = drift.clone();
    }
    let count = count(db, task)?;
    if reason == super::no_progress::BLOCKER {
        // Stop the ordinary repair loop. Only one explicit change of strategy
        // may continue this verification loop before a runtime pause.
        let Some((_, observed)) = latest(db, task, super::no_progress::EVENT)? else {
            return Err(CoreError::Refused("automatic_evidence_missing"));
        };
        let commands: Vec<String> = observed["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c.as_str().map(str::to_owned))
            .collect();
        let (history, _, _) = guard::observe_tx(
            db,
            task,
            "stop",
            "",
            &format!("{reason}|{}", commands.join("|")),
            json!({"stop":reason,"cycles":observed["cycles"],"rule":observed["rule"]}),
            false,
            |_| Verdict::Continue {
                rung: "coordinator_decision",
            },
        )?;
        let attempt = question_attempt(db, task, &history.key)?;
        let ru = domain::task_language_tx(db, task)? == "ru";
        let fixed = routes_unchanged(db, task, revision)?;
        let choices: Vec<_> = STRATEGIES
            .into_iter()
            .filter(|s| *s != "repair" && !(fixed && *s == "escalate_route"))
            .collect();
        details["strategy_owner"] = json!("coordinator");
        details["available_recovery_strategies"] = json!(choices);
        details["loop_key"] = json!(history.key);
        details["loop"] = loop_json(&history, "stop");
        details["no_progress"] = observed;
        details["switch_coordinator"] = json!(false);
        return technical_question_tx(
            db,
            task,
            revision,
            reason,
            &history,
            &commands,
            details,
            "The same verification failures recurred. Identify the failed assumption and choose a different strategy. Preserve every required check. Do not repeat unchanged commands.",
            attempt,
            ru,
        );
    }
    if reason == "project_unobservable_too_many_paths" {
        // A path-cap refusal is a deterministic observation blocker. The bounded
        // technical consultation may re-check it once; otherwise the runtime pauses
        // the task with its report before planning can create another revision.
        let observed = native_driver_stopped_count(db, task, reason)?;
        let (history, _, _) = guard::observe_tx(
            db,
            task,
            "stop",
            "",
            reason,
            json!({"stop":reason,"observed":observed}),
            false,
            |_| Verdict::Break {
                action: "ask_owner",
            },
        )?;
        let ru = domain::task_language_tx(db, task)? == "ru";
        let name = task_name(db, task)?;
        let text = if ru {
            format!(
                "Задача «{name}» остановлена: наблюдение проекта превысило лимит путей. Подтверждённых остановок драйвера: {observed}. Уточните область проекта, выберите повторную проверку или разрешите настройку Git: Cortex сам выполнит её один раз."
            )
        } else {
            format!(
                "Task \"{name}\" stopped because project observation exceeded the path limit. Confirmed driver stops: {observed}. Narrow the project scope, choose a single retry, or authorize the Git setup, which Cortex runs itself once."
            )
        };
        let attempt = question_attempt(db, task, &history.key)?;
        details["path_observation"] = json!({"reason":reason,"driver_stops":observed});
        details["switch_coordinator"] = json!(false);
        details["pause_kind"] = json!(OBSTACLE_PAUSE);
        details["resume_state"] = json!(state.as_str());
        details["revision"] = json!(revision);
        return technical_question_tx(
            db,
            task,
            revision,
            reason,
            &history,
            &[],
            details,
            &text,
            attempt,
            ru,
        );
    }
    let unknown = reason.ends_with("outcome_unknown")
        || reason.ends_with("unconfirmed")
        || reason == "session_already_provisioned";
    if unknown {
        // Recorded for the coordinator; the effects are settled for re-verification
        // when the continuation resumes, once every owned process is gone.
        details["uncertain"] = json!(true);
        details["unknown_effects"] = json!(effects::current_effects(db, task)?);
    }
    let dead_end = if reason == "review_incomplete" {
        repeated_review_dead_end(db, task)?
    } else {
        None
    };
    if let Some((item, count)) = &dead_end {
        details["review_dead_end"] = json!({"item":item,"count":count});
    }
    // Why the attempt failed decides what happens next: missing access waits for the
    // owner's action, an outage for the runtime's own recheck, an owner decision for
    // the owner's answer, an interruption resumes on the same rung; only a failure of
    // the work takes the next rung of the ladder.
    let (found, node) = if let Some((review, _)) = blocked_review {
        (
            Some(obstacles::Classification::blocked_review()),
            Some(review.to_owned()),
        )
    } else if route_blocked(reason) {
        (None, None)
    } else {
        let (found, node) = obstacles::classify_stop(db, task, revision, reason)?;
        (Some(found), node)
    };
    if blocked_review.is_none() && matches!(reason, "review_incomplete" | "review_blocked") {
        if let (Some(found), Some(node)) = (
            found.as_ref().filter(|f| f.coordinator_required),
            node.as_deref(),
        ) {
            details["review_evidence_gap"] =
                review_evidence_gap(db, task, revision, node, reason, &found.detail)?;
        }
    }
    let class = found.as_ref().map(|f| f.class);
    let infra = if class == Some(obstacles::TECHNICAL) {
        infrastructure_stop(db, task, revision, reason)?
    } else {
        None
    };
    let drift_assignment: Option<String> =
        match (found.as_ref().map(|f| f.rule), node.as_deref()) {
            (Some("checkout_drift"), Some(review)) => db
                .query_row(
                    "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                    (task, revision, review),
                    |r| r.get(0),
                )
                .optional()?
                .flatten(),
            _ => None,
        };
    let classified = |obstacle: Option<&String>| -> Option<Value> {
        found.as_ref().map(|found| {
            let mut c = found.to_json();
            c["node"] = json!(node);
            c["revision"] = json!(revision);
            c["stop"] = json!(reason);
            c["obstacle"] = json!(obstacle);
            if let Some(drift) = &completion_drift {
                c["completion_drift"] = drift.clone();
            }
            if let Some(infra) = infra {
                c["infrastructure"] = json!(infra);
            }
            // The failed review behind checkout drift is retried by its assignment
            // once the wait ends (`obstacles::retry_unblocked_tx`).
            if found.rule == "checkout_drift" {
                c["assignment_ref"] = json!(drift_assignment);
            }
            c
        })
    };
    // A failure of the work: one sighting of its fingerprint, and the rung (or the
    // loop break) it takes.
    let mut skip: Vec<&str> = Vec::new();
    let mut ladder = None;
    let repeated_goal = details["strategy_change_required"].is_object();
    if class == Some(obstacles::TECHNICAL) && infra.is_none() {
        let detail = found.as_ref().map(|f| f.detail.as_str()).unwrap_or("");
        let (failed, subject, mut items) = stop_fingerprint(db, task, revision, reason, detail)?;
        // The outstanding statements are evidence for the owner. Swapping one
        // undelivered outcome for another cannot create a fresh loop fingerprint.
        if reason == "goal_not_met" {
            items = details["undelivered"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|outcome| outcome["statement"].as_str().map(str::to_owned))
                .collect();
        }
        if routes_unchanged(db, task, revision)? {
            skip.push("escalate_route");
        }
        // A plain repair on the same route already failed to deliver this set.
        if reason == "native_turn_degenerate" || repeated_goal {
            skip.push("repair");
        }
        let review = if reason == "review_incomplete"
            && plan::plan_in_force(db, task)?
                .is_none_or(|plan| plan::after_verification(&plan).is_empty())
            && !plan::verified_outcomes_pending(db, task)?
        {
            disclosable_review(db, task, revision)?
        } else {
            None
        };
        // A review whose dead ends are only items the owner already decided about is
        // disclosed at once on that decision: the owner is never asked the same
        // question twice. Items its tools cannot reach are not the owner's decision
        // yet: once every strategy met them, the owner is asked (close as is or not).
        let answered = found
            .as_ref()
            .is_some_and(|f| f.rule == "owner_decision_answered")
            && review.is_some()
            && blocked_items(&dead_end_event(db, task, revision)?.unwrap_or(Value::Null))
                .iter()
                .all(|b| b["blocker"] == obstacles::OWNER_DECISION);
        let (history, verdict, _) = guard::observe_tx(
            db,
            task,
            "stop",
            "",
            &subject,
            json!({"stop":reason,"failed_node":failed,"items":items}),
            // A new plan or diagnosis alone cannot renew coordinator recovery.
            // Completed independent work or a passed check can.
            technical::coordinator_cannot_continue(reason, &details),
            |h| {
                if answered {
                    return Verdict::Break { action: "disclose" };
                }
                // A stalled coordinator has fewer attempts. Keep that bound
                // even if its decisions use one strategy with new guidance.
                let limit = match reason {
                    COORDINATOR_NO_PROGRESS => COORDINATOR_NO_PROGRESS_RUNGS,
                    "native_turn_degenerate" => STRATEGIES.len() - skip.len(),
                    _ => usize::MAX,
                };
                if h.rungs_used.len() >= limit
                    || (!matches!(
                        reason,
                        "review_cycle_limit" | super::review::FINDINGS_DECISION
                    ) && guard::next_rung(&STRATEGIES, h, &skip, None).is_none())
                {
                    return Verdict::Break {
                        action: "ask_owner",
                    };
                }
                Verdict::Continue {
                    rung: "coordinator_decision",
                }
            },
        )?;
        if verdict == (Verdict::Break { action: "disclose" }) {
            if let (Some(review), Some(c)) = (review, classified(None)) {
                event_tx(db, task, "FAILURE_CLASSIFIED", c)?;
                let blocked =
                    blocked_items(&dead_end_event(db, task, revision)?.unwrap_or(Value::Null));
                let limits = disclose_review_tx(
                    db,
                    task,
                    revision,
                    review,
                    &blocked,
                    &history.key,
                    if answered {
                        "owner_decision_answered"
                    } else {
                        "ladder_exhausted"
                    },
                )?;
                guard::broken_tx(
                    db,
                    task,
                    &history,
                    "stop",
                    "disclose",
                    json!(limits),
                    json!({"stop":reason,"items":items}),
                )?;
                return Ok(domain::task_tx(db, task)?.0);
            }
        }
        ladder = Some((history, verdict, items));
    }
    let obstacle = match &found {
        Some(found) => obstacles::open_obstacle_tx(db, task, found, node.as_deref(), revision)?,
        None => None,
    };
    if let Some(c) = classified(obstacle.as_ref()) {
        details["class"] = json!(c["class"]);
        event_tx(db, task, "FAILURE_CLASSIFIED", c.clone())?;
        if class != Some(obstacles::TECHNICAL)
            || found.as_ref().is_some_and(|f| f.coordinator_required)
        {
            details["classification"] = c;
        }
    }
    if route_blocked(reason) {
        details["pause_kind"] = json!("external_blocker");
        details["strategy"] = json!("retry_unblocked");
        details["instruction"] =
            json!("The previous route is available again. Continue from the retained work state.");
        details["resume_unchanged_phase"] = json!(state);
        details["switch_coordinator"] = json!(false);
        event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
        domain::state_tx(db, task, TaskState::Recovering, Some(PAUSED))?;
        return Ok(TaskState::Recovering);
    }
    if infra.is_none() {
        if class != Some(obstacles::TECHNICAL) {
            waits::cancel_tx(db, task, None, "automatic_stop", "cancelled")?;
            domain::cancel_nodes_tx(db, task, domain::CancellationCause::AutomaticStop)?;
        }
        domain::revoke_tx(db, task, None)?;
    }
    match class {
        Some(obstacles::ACCESS | obstacles::EXTERNAL_OUTAGE) => {
            // No rung is used: the task waits, without model calls, until the owner's
            // action is resolved or the host answers, then retries the blocked work.
            details["pause_kind"] = json!(OBSTACLE_PAUSE);
            details["obstacles"] = json!(obstacle.into_iter().collect::<Vec<_>>());
            details["resume_state"] = json!("PLANNING");
            // A review that failed only because another actor kept changing the
            // checkout is run again by the runtime once the wait ends, without a
            // coordinator turn (`resume_tx`).
            if found.as_ref().is_some_and(|f| f.rule == "checkout_drift") {
                if let Some(review) = node.as_deref() {
                    details["resume_state"] = json!("EXECUTING");
                    details["resume_review"] = json!(review);
                }
            }
            details["strategy"] = json!("retry_unblocked");
            details["instruction"] = json!(strategy_instruction("retry_unblocked"));
            event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
            domain::state_tx(db, task, TaskState::Recovering, Some(PAUSED))?;
            return Ok(TaskState::Recovering);
        }
        Some(obstacles::OWNER_DECISION) => {
            // No rung is used: the next coordinator turn asks the owner.
            let decisions = obstacles::open_decisions(db, task)?;
            let detail = found.as_ref().map(|f| f.detail.clone()).unwrap_or_default();
            details["strategy"] = json!("ask_owner");
            details["instruction"] = json!(obstacles::ask_owner_instruction(&detail));
            details["decisions"] = json!(decisions
                .iter()
                .map(|d| d["id"].clone())
                .collect::<Vec<_>>());
            details["switch_coordinator"] = json!(false);
            event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
            domain::state_tx(db, task, TaskState::Recovering, Some(PENDING))?;
            return Ok(TaskState::Recovering);
        }
        _ => {}
    }
    if let Some(infra) = infra {
        // The same interruption repeating without progress is waited out
        // without model calls. Eligibility to resume does not select a strategy.
        // At the task-stop boundary this code comes from a dispatched coordinator
        // prompt. Worker prompt errors go through worker retry; start failure,
        // service restart and owner pause keep their own policies.
        let coordinator_interruption =
            reason == COORDINATOR_TURN_INTERRUPTED && infra == "runtime_restart";
        let (history, verdict, _) = guard::observe_tx(
            db,
            task,
            "infrastructure",
            "",
            &format!("{reason} | {infra}"),
            json!({"stop":reason,"class":infra}),
            true,
            |h| {
                if coordinator_interruption
                    && h.count >= INFRA_LOOP
                    && h.breaks + 1 >= COORDINATOR_INTERRUPTION_SERIES_LIMIT
                {
                    Verdict::Break {
                        action: "ask_owner",
                    }
                } else if reason == INVALID_SESSION_LAUNCH || h.count >= INFRA_LOOP {
                    Verdict::Break {
                        action: "infrastructure_wait",
                    }
                } else {
                    Verdict::Continue { rung: "resume" }
                }
            },
        )?;
        details["class"] = json!("infrastructure");
        details["infrastructure"] = json!(infra);
        details["count"] = json!(count);
        details["strategy"] = json!("resume_current");
        details["instruction"] = json!(INFRA_NOTE);
        details["resume_unchanged_phase"] = json!(state);
        details["switch_coordinator"] = json!(false);
        details["loop_key"] = json!(history.key);
        details["loop"] = loop_json(&history, "infrastructure");
        if matches!(
            verdict,
            Verdict::Break {
                action: "ask_owner"
            }
        ) {
            let ru = domain::task_language_tx(db, task)? == "ru";
            let name = task_name(db, task)?;
            let failure = domain::owner_readable_blocker(reason, ru);
            let text = if ru {
                format!(
                    "Задача «{name}»: {failure}. Это шестая серия одинаковых прерываний без продвижения. Автоматические повторы приостановлены. Как продолжить?"
                )
            } else {
                format!(
                    "Task \"{name}\": {failure}. This is the sixth series of identical interruptions without progress. Automatic retries are paused. How should it continue?"
                )
            };
            let attempt = question_attempt(db, task, &history.key)?;
            return technical_question_tx(
                db,
                task,
                revision,
                reason,
                &history,
                &[],
                details,
                &text,
                attempt,
                ru,
            );
        }
        if matches!(verdict, Verdict::Break { .. }) {
            let wait = guard::backoff_seconds(history.breaks + 1);
            details["pause_kind"] = json!(INFRASTRUCTURE_PAUSE);
            details["not_before"] = json!(unix_now() + wait);
            details["backoff_seconds"] = json!(wait);
            guard::broken_tx(
                db,
                task,
                &history,
                "infrastructure",
                "infrastructure_wait",
                json!([]),
                json!({"stop":reason,"class":infra,"backoff_seconds":wait}),
            )?;
            event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
            domain::state_tx(db, task, TaskState::Recovering, Some(PAUSED))?;
            return Ok(TaskState::Recovering);
        }
        event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
        domain::state_tx(db, task, TaskState::Recovering, Some(PENDING))?;
        return Ok(TaskState::Recovering);
    }
    let next = count + 1;
    // Only a classified work failure can reach this point. Never infer a
    // strategy from a task-wide count when its fingerprint is missing.
    let (history, verdict, items) = ladder
        .as_ref()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    details["count"] = json!(next);
    details["loop_key"] = json!(history.key);
    details["loop"] = loop_json(history, "stop");
    details["switch_coordinator"] = json!(false);
    if matches!(verdict, Verdict::Break { .. }) {
        return loop_question_tx(db, task, revision, reason, history, items, details);
    }
    details["strategy_owner"] = json!("coordinator");
    let mut choices = STRATEGIES
        .iter()
        .filter(|strategy| !skip.contains(strategy))
        .copied()
        .filter(|strategy| {
            !repeated_goal || !history.rungs_used.iter().any(|used| used == strategy)
        })
        .collect::<Vec<_>>();
    if matches!(
        reason,
        "review_cycle_limit" | super::review::FINDINGS_DECISION
    ) && state == TaskState::Reviewing
    {
        if let Some(packet) = super::review::targeted_recovery_packet(db, task, revision, reason)? {
            details["review_recovery"] = packet;
            choices.push(TARGETED_REPAIR);
        } else if let Some(packet) = super::review::review_handoff(db, task, revision)? {
            details["review_recovery"] = packet;
        }
    }
    details["available_recovery_strategies"] = json!(choices);
    details["previous_decisions"] = json!(db.prepare(
        "SELECT json_extract(payload_json,'$.revision'),json_extract(payload_json,'$.strategy'),
                json_extract(payload_json,'$.consultation_guidance')
         FROM runtime_events WHERE task_id=?1 AND id>?2 AND type='AUTOMATIC_CONTINUATION'
           AND json_extract(payload_json,'$.loop_key')=?3
           AND json_type(payload_json,'$.consultation_guidance')='text'
         ORDER BY id DESC LIMIT 6"
    )?.query_map((task,history.since,&history.key),|row| Ok(json!({
        "revision":row.get::<_,i64>(0)?, "strategy":row.get::<_,String>(1)?,
        "reason":row.get::<_,String>(2)?
    })))?.collect::<Result<Vec<_>,_>>()?);
    let ru = domain::task_language_tx(db, task)? == "ru";
    let attempt = question_attempt(db, task, &history.key)?;
    technical_question_tx(
        db,
        task,
        revision,
        reason,
        history,
        items,
        details,
        if reason == COORDINATOR_NO_PROGRESS {
            "The coordinator used its continuation allowance without new task evidence or owner input. Identify what was repeated and why it failed. Choose an available strategy that changes the preconditions of the action, preserving completed work and mandatory checks."
        } else if repeated_goal {
            "Independent review found the same outcomes still undelivered. Choose an unused strategy and explain how you will demonstrate delivery of those outcomes."
        } else {
            "Choose a changed recovery approach from the retained failure evidence."
        },
        attempt,
        ru,
    )
}

/// Fixed ids of the loop question's answers, in option order.
pub const LOOP_OPTIONS: [&str; 4] = [
    "retry_now",
    "other_approach",
    "accept_unverified",
    "retry_later",
];
const LOOP_OPTIONS_EN: [&str; 4] = [
    "Retry now: start a new round of every strategy",
    "Another approach: describe in your answer what to do differently",
    "Accept unverified: record this as not verified and finish the task",
    "Retry later: try again automatically in 30 minutes",
];
const LOOP_OPTIONS_RU: [&str; 4] = [
    "Повторить сейчас: начать новый круг всех стратегий",
    "Другой подход: опишите в ответе, что сделать иначе",
    "Принять без проверки: отметить как непроверенное и завершить задачу",
    "Повторить позже: автоматически через 30 минут",
];
const INTERRUPTION_OPTIONS: [&str; 3] = ["retry_now", "other_approach", "retry_later"];
const INTERRUPTION_OPTIONS_EN: [&str; 3] = [
    "Retry now: continue on the current approach",
    LOOP_OPTIONS_EN[1],
    LOOP_OPTIONS_EN[3],
];
const INTERRUPTION_OPTIONS_RU: [&str; 3] = [
    "Повторить сейчас: продолжить с текущим подходом",
    LOOP_OPTIONS_RU[1],
    LOOP_OPTIONS_RU[3],
];
const GOAL_OPTIONS_EN: [&str; 3] = [LOOP_OPTIONS_EN[0], LOOP_OPTIONS_EN[1], LOOP_OPTIONS_EN[3]];
const GOAL_OPTIONS_RU: [&str; 3] = [LOOP_OPTIONS_RU[0], LOOP_OPTIONS_RU[1], LOOP_OPTIONS_RU[3]];
/// `git_setup` authorizes one runtime-owned recovery action before the re-check: the
/// host initializes Git in the verified project folder when it is in no repository and
/// adds local ignore rules (`.git/info/exclude`) for generated folders, then repeats the
/// observation once (`PROJECT_GIT_SETUP`). It is listed before the last option, which
/// stays the recommended one.
const PATH_OPTIONS: [&str; 5] = [
    "retry_now",
    GIT_SETUP_CHOICE,
    "other_approach",
    "accept_unverified",
    "retry_later",
];
/// The owner's answer that authorizes the runtime Git setup for a path-limit stop.
pub const GIT_SETUP_CHOICE: &str = "git_setup";
const PATH_OPTIONS_EN: [&str; 5] = [
    "Retry now: re-check the current project folder once",
    "Set up Git: initialize Git here, ignore generated folders, then re-check once",
    LOOP_OPTIONS_EN[1],
    LOOP_OPTIONS_EN[2],
    LOOP_OPTIONS_EN[3],
];
const PATH_OPTIONS_RU: [&str; 5] = [
    "Повторить сейчас: один раз перепроверить текущую папку проекта",
    "Настроить Git: инициализировать Git здесь, игнорировать генерируемые папки и один раз перепроверить",
    LOOP_OPTIONS_RU[1],
    LOOP_OPTIONS_RU[2],
    LOOP_OPTIONS_RU[3],
];

fn question_options(
    retry_only: bool,
    goal_not_met: bool,
    ru: bool,
) -> (&'static [&'static str], &'static [&'static str]) {
    match (retry_only, goal_not_met, ru) {
        (_, true, true) => (&INTERRUPTION_OPTIONS, &GOAL_OPTIONS_RU),
        (_, true, false) => (&INTERRUPTION_OPTIONS, &GOAL_OPTIONS_EN),
        (true, false, true) => (&INTERRUPTION_OPTIONS, &INTERRUPTION_OPTIONS_RU),
        (true, false, false) => (&INTERRUPTION_OPTIONS, &INTERRUPTION_OPTIONS_EN),
        (false, false, true) => (&LOOP_OPTIONS, &LOOP_OPTIONS_RU),
        (false, false, false) => (&LOOP_OPTIONS, &LOOP_OPTIONS_EN),
    }
}

fn interruption_question(details: &Value) -> bool {
    details["reason"] == COORDINATOR_TURN_INTERRUPTED && details["loop"]["kind"] == "infrastructure"
}

fn question_attempt(db: &Connection, task: &str, key: &str) -> CoreResult<i64> {
    let prefix = format!("runtime:loop:{key}:");
    Ok(db.query_row(
        "SELECT max(
             (SELECT count(*)+1 FROM runtime_events WHERE task_id=?1 AND type='LOOP_BROKEN'
                AND json_extract(payload_json,'$.key')=?2 AND json_extract(payload_json,'$.action')='ask_owner'
                AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)),
             (SELECT coalesce(max(CAST(substr(dedup_key, length(?3)+1) AS INTEGER)),0)+1
                FROM pending_questions
                WHERE task_id=?1 AND substr(dedup_key,1,length(?3))=?3
                  AND substr(dedup_key,length(?3)+1) GLOB '[0-9]*'))",
        (task, key, &prefix),
        |r| r.get(0),
    )?)
}

/// The wait of a `retry_later` answer, without model calls.
pub const RETRY_LATER_SECONDS: i64 = 30 * 60;

/// The task's name for the owner: the first line of its description (or goal).
pub(crate) fn task_name(db: &Connection, task: &str) -> CoreResult<String> {
    let text: Option<String> = db
        .query_row(
            "SELECT coalesce(
                (SELECT t.description FROM workspace_tasks t JOIN workspace_executions e USING(task_id)
                 WHERE e.runtime_task_id=?1 LIMIT 1),
                (SELECT json_extract(payload_json,'$.goal') FROM runtime_events
                 WHERE task_id=?1 AND type='NATIVE_START_ADMITTED' ORDER BY id LIMIT 1))",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let line = text
        .as_deref()
        .and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or(task);
    let mut name: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        name.push('…');
    }
    Ok(name)
}

/// The ladder strategies the runtime resumed with for `history`'s loop since its
/// window started, in order and in plain words.
pub(super) fn tried_strategies(
    db: &Connection,
    task: &str,
    history: &super::loop_guard::History,
    ru: bool,
) -> CoreResult<Vec<&'static str>> {
    let strategies = db
        .prepare(
            "SELECT json_extract(payload_json,'$.evidence.strategy') FROM runtime_events
            WHERE task_id=?1 AND type='AUTOMATIC_RESUMED' AND id>?2
                AND coalesce(json_extract(payload_json,'$.evidence.targeted_repair_withdrawn'),0)=0
                AND json_extract(payload_json,'$.evidence.loop_key')=?3 ORDER BY id",
        )?
        .query_map((task, history.since, &history.key), |row| {
            row.get::<_, Option<String>>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .filter_map(|strategy| match (strategy.as_str(), ru) {
            ("repair", false) => Some("repair"),
            (TARGETED_REPAIR, false) => Some("targeted review repair"),
            ("escalate_route", false) => Some("stronger model"),
            ("consult", false) => Some("senior consultation"),
            ("reassign", false) => Some("reassignment"),
            ("repair", true) => Some("исправление"),
            (TARGETED_REPAIR, true) => Some("исправление по замечаниям ревью"),
            ("escalate_route", true) => Some("более сильная модель"),
            ("consult", true) => Some("консультация старшего специалиста"),
            ("reassign", true) => Some("переназначение"),
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(strategies)
}

/// The loop's recovery budget is exhausted and the failure cannot be disclosed.
/// The runtime describes the stop in the task language from retained recovery
/// evidence and hands it to the bounded technical consultation; when that finds
/// nothing more to try the coordinator resolves a bounded delivery decision.
pub(super) fn loop_question_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    reason: &str,
    history: &super::loop_guard::History,
    items: &[String],
    details: Value,
) -> CoreResult<TaskState> {
    let attempt = question_attempt(db, task, &history.key)?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let name = task_name(db, task)?;
    let failure = domain::owner_readable_blocker(reason, ru);
    let detail: String = items
        .iter()
        .take(2)
        .map(|i| i.chars().take(120).collect::<String>())
        .collect::<Vec<_>>()
        .join("; ");
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    let strategies = tried_strategies(db, task, history, ru)?;
    let recovery = if strategies.is_empty() {
        String::new()
    } else if ru {
        format!(
            " Автоматическое восстановление продолжалось со следующими стратегиями: {}.",
            strategies.join(", ")
        )
    } else {
        format!(
            " Automatic recovery resumed with these strategies: {}.",
            strategies.join(", ")
        )
    };
    // A review or verification limit says what the recorded work looks like: the
    // reviewer's summary, the remaining findings and the exact report to open. The
    // question is bound to the task revision and carries the same targets the stop
    // question does, so the owner never decides without the findings.
    let mut details = details;
    let mut work = String::new();
    if reason.starts_with("review_") || reason == "verification_failed" {
        if let Ok(notice) = super::stop_notice::explain_tx(db, task, reason, ru) {
            work = format!(" {}", notice.what);
            details["owner_notice"] = json!({
                "headline":notice.headline,"explanation":notice.what,"targets":notice.targets,
                "revision":revision,
            });
        }
    }
    let text = if ru {
        format!(
            "Задача «{name}»: {failure}{detail}. Лимит восстановления исчерпан.{recovery}{work} Как продолжить? Вопрос №{attempt}."
        )
    } else {
        format!(
            "Task \"{name}\": {failure}{detail}. The recovery limit was reached.{recovery}{work} How should it continue? Question {attempt}."
        )
    };
    technical_question_tx(
        db, task, revision, reason, history, items, details, &text, attempt, ru,
    )
}

/// Admission at an ordinary task's planning boundary, before its first accepted plan.
#[derive(Debug, PartialEq, Eq)]
pub enum InitialPlanning {
    Proceed,
    CorrectOnce,
    WaitingForOwner,
}

/// The dead end after the automatic senior consultation: the task resumed into PLANNING
/// on the `consult` rung, and a coordinator turn since then ended with no plan, no
/// consultation request, no owner input and no question. Do not open a second
/// consultation here: the consultation was the bounded recovery decision for this
/// stop. Resolve the remaining delivery decision directly.
pub fn consultation_dead_end_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    if domain::task_tx(db, task)?.0 != TaskState::Planning {
        return Ok(false);
    }
    if crate::workspace::worktrees::assignments::planning_wait_pending(db, task)? {
        return Ok(false);
    }
    let resumed: Option<i64> = db
        .query_row(
            "SELECT id FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_RESUMED'
             AND json_extract(payload_json,'$.evidence.strategy')='consult'
             ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    let Some(resumed) = resumed else {
        return Ok(false);
    };
    let (progressed, turns): (bool, i64) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2 AND type IN
            ('PLAN_ACCEPTED','REPLAN_REQUEST_ACCEPTED','CONSULTATION_REQUIRED','USER_ANSWER_RECEIVED',
             'USER_STEERING','OWNER_RETRY_REQUESTED','OWNER_TASK_RESUMED','TASK_REOPENED',
             'AUTOMATIC_CONTINUATION','AUTOMATIC_PAUSED','PLAN_SUBMISSION_WAIT_SETTLED')),
         (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?2 AND type='NATIVE_COORDINATOR_CONTINUED')",
        (task, resumed),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (checkpoint, _) = coordinator_continuation_window(db, task)?;
    if progressed || checkpoint > resumed || turns < 1 {
        return Ok(false);
    }
    let reason = crate::scheduler::retry::NO_PLAN_CLASS;
    let revision = domain::task_tx(db, task)?.1;
    let evidence = json!({"resumed_event":resumed,"coordinator_turns":turns});
    let key = super::loop_guard::key(reason, "", "coordinator");
    let history = super::loop_guard::history(db, task, &key, false)?;
    event_tx(db, task, "CONSULTATION_NO_PLAN", evidence.clone())?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let summary = if ru {
        "Координатор завершил шаг восстановления с консультацией без принятого плана."
    } else {
        "The coordinator ended the consultation recovery step without an accepted plan."
    };
    delivery::stage_tx(
        db,
        task,
        &history,
        json!({"reason":reason,
        "tried":["senior technical consultation"],"blocked":summary,
        "details":{"resumed_event":resumed,"coordinator_turns":turns,
            "consultation_dead_end":true,"revision":revision}}),
    )?;
    Ok(true)
}

pub fn coordinator_continuations(db: &Connection, task: &str) -> CoreResult<i64> {
    Ok(coordinator_continuation_window(db, task)?.1)
}

/// Count admitted continuation turns after a changed input, new retained evidence
/// or the start of a bounded recovery round. Proposal acceptance alone does not
/// demonstrate progress. Receipt ids and repeated evidence do not renew the round.
fn coordinator_continuation_window(db: &Connection, task: &str) -> CoreResult<(i64, i64)> {
    if crate::workspace::worktrees::assignments::planning_wait_pending(db, task)? {
        return Ok((0, 0));
    }
    Ok(db.query_row(
        "WITH submitted AS (
            SELECT coalesce(max(id),0) AS id FROM runtime_events
            WHERE task_id=?1 AND type=?2
        ), parts AS (
            SELECT e.id, json_array_length(e.payload_json,'$.tasks') AS items,
                sum(json_extract(e.payload_json,'$.part')=1) OVER (ORDER BY e.id) AS draft
            FROM runtime_events e CROSS JOIN submitted s
            WHERE e.task_id=?1 AND e.type=?3 AND e.id>s.id
        ), sizes AS (
            SELECT id, sum(items) OVER (PARTITION BY draft ORDER BY id) AS size
            FROM parts
        ), growth AS (
            SELECT id, size, max(size) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING
                AND 1 PRECEDING) AS previous_max
            FROM sizes
        ), settings AS (
            SELECT id,json_extract(payload_json,'$.settings') AS task_settings,
                lag(json_extract(payload_json,'$.settings')) OVER (ORDER BY id) AS prior_settings
            FROM runtime_events WHERE task_id=?1 AND type='NATIVE_TASK_SETTINGS'
        ), evidence AS (
            SELECT e.id, e.type, CASE e.type
              WHEN 'PLAN_ACCEPTED' THEN json_remove(json_extract(e.payload_json,'$.plan'),
                  '$._retained_execution')
              WHEN 'WORKER_COMPLETED' THEN json_array(json_extract(e.payload_json,'$.result.report_digest'),
                  json_extract(e.payload_json,'$.result.project_digest'),
                  json_extract(e.payload_json,'$.result.review_digest'),
                  json_extract(e.payload_json,'$.result.verdict'))
              WHEN 'TASK_PROGRESS' THEN json_array(json_extract(e.payload_json,'$.kind'),
                  json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.count'))
              ELSE json_array(
                  coalesce(json_extract(e.payload_json,'$.observed_checkout_digest'),
                           json_extract(e.payload_json,'$.revision_digest')),
                  json_extract(e.payload_json,'$.failure_scenarios'),
                  (SELECT json_group_array(key) FROM (
                      SELECT DISTINCT json_array(json_extract(c.value,'$.argv'),json_extract(c.value,'$.name'),
                          json_extract(c.value,'$.exit_code'),json_extract(c.value,'$.complete')) AS key
                      FROM json_each(e.payload_json,'$.checks') c ORDER BY key)))
              END AS identity
            FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
              AND (e.type IN ('PLAN_ACCEPTED','VERIFICATION_PASSED','VERIFICATION_FAILED')
                OR (e.type='WORKER_COMPLETED' AND json_type(e.payload_json,'$.result.report_digest')='text')
                OR (e.type='TASK_PROGRESS' AND json_extract(e.payload_json,'$.kind') IN
                    ('node_completed','check_passed','review_passed')
                    AND json_type(e.payload_json,'$.node')='text'))
        ), unique_evidence AS (
            SELECT min(id) AS first_id FROM evidence GROUP BY type,identity
        ), boundary AS (
            SELECT max(
                (SELECT id FROM submitted),
                coalesce((SELECT max(id) FROM growth WHERE size>coalesce(previous_max,0)),0),
                coalesce((SELECT max(id) FROM settings WHERE task_settings IS NOT prior_settings),0),
                coalesce((SELECT max(first_id) FROM unique_evidence),0),
                coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
                    ('USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','USER_STEERING',
                     'OWNER_WRITE_ALLOWED','AUTOMATIC_RESUMED','OWNER_TASK_RESUMED',
                     'TASK_REOPENED','PLAN_SUBMISSION_WAIT_SETTLED')),0)) AS since
        )
        SELECT since,(SELECT count(*) FROM runtime_events
            WHERE task_id=?1 AND type='NATIVE_COORDINATOR_CONTINUED' AND id>since) FROM boundary",
        (task, super::sprint_planning::SUBMITTED, super::sprint_planning::PART),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Count actual, clean coordinator settlements, not redispatches, prose, or feed
/// reads. Replacements and automatic resumes do not renew this budget. A real
/// owner answer, message, reopen or explicit Resume can change the situation.
pub fn initial_planning_tx(db: &Transaction<'_>, task: &str) -> CoreResult<InitialPlanning> {
    if domain::task_tx(db, task)? != (TaskState::Planning, 0)
        || latest(db, task, "SPRINT_PLANNING_BOUND")?.is_some()
    {
        return Ok(InitialPlanning::Proceed);
    }
    if crate::workspace::worktrees::assignments::planning_wait_pending(db, task)? {
        return Ok(InitialPlanning::Proceed);
    }
    let turns: i64 = db.query_row(
        "WITH owner_input AS (
            SELECT coalesce(max(id),0) AS since FROM runtime_events WHERE task_id=?1 AND type IN
              ('USER_ANSWER_RECEIVED','USER_STEERING','TASK_REOPENED','OWNER_TASK_RESUMED',
               'PLAN_SUBMISSION_WAIT_SETTLED')
              OR task_id=?1 AND type='AUTOMATIC_RESUMED'
                AND json_extract(payload_json,'$.evidence.consultation_event') IS NOT NULL
                AND json_extract(payload_json,'$.evidence.initial_planning')=1
        )
        SELECT count(*) FROM (
            SELECT e.id FROM runtime_events e JOIN delegation_provisioning p
              ON p.task_id=e.task_id AND p.channel_id=json_extract(e.payload_json,'$.channel_id')
            CROSS JOIN owner_input
            WHERE e.task_id=?1 AND e.type='NATIVE_TURN_SETTLED'
              AND p.role_id='orchestrator'
              AND json_extract(e.payload_json,'$.stop_reason')='end_turn'
              AND e.id>owner_input.since
              AND NOT EXISTS(SELECT 1 FROM runtime_events consultation WHERE consultation.task_id=e.task_id
                AND consultation.type='TECHNICAL_RECOVERY_CHANNEL'
                AND json_extract(consultation.payload_json,'$.channel_id')=p.channel_id)
              AND EXISTS(SELECT 1 FROM runtime_events opened WHERE opened.task_id=e.task_id
                AND opened.type='NATIVE_SESSION_CONFIGURED' AND opened.id>owner_input.since
                AND opened.id<e.id AND json_extract(opened.payload_json,'$.channel_id')=p.channel_id)
            LIMIT 2)",
        [task],
        |r| r.get(0),
    )?;
    match turns {
        0 => return Ok(InitialPlanning::Proceed),
        1 => return Ok(InitialPlanning::CorrectOnce),
        _ => {}
    }
    require_processes_gone(db, task)?;
    let reason = COORDINATOR_NO_PROGRESS;
    use super::loop_guard::{self as guard, Verdict};
    let (history, _, _) = guard::observe_tx(
        db,
        task,
        "stop",
        "",
        "initial_planning_no_checkpoint",
        json!({"stop":reason,"settled_turns":turns}),
        false,
        |_| Verdict::Break {
            action: "ask_owner",
        },
    )?;
    let attempt = question_attempt(db, task, &history.key)?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let name = task_name(db, task)?;
    let text = if ru {
        format!(
            "Задача «{name}» ещё не выполнена: после двух ходов координатора нет ни принятого плана, ни результата. Автоматические повторы приостановлены. Добавьте недостающие сведения или выберите, как продолжить."
        )
    } else {
        format!(
            "Task \"{name}\" is still incomplete: two coordinator turns ended without an accepted plan or result. Automatic retries are paused. Add missing information or choose how to continue."
        )
    };
    technical_question_tx(
        db,
        task,
        0,
        reason,
        &history,
        &[],
        json!({"reason":reason,"revision":0,"initial_planning":true,"settled_turns":turns,
            "loop_key":history.key,"switch_coordinator":false}),
        &text,
        attempt,
        ru,
    )?;
    Ok(InitialPlanning::WaitingForOwner)
}

/// Break a coordinator replan loop through the same runtime-owned path the automatic
/// loop guards use. The coordinator diagnoses the failed handoffs on its scoped
/// channel and supplies a different grounded approach for the next plan.
pub(crate) fn replan_limit_question_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    observed: i64,
) -> CoreResult<Value> {
    let key = super::loop_guard::key("replan_no_forward_progress", "", "handoff");
    let history = super::loop_guard::history(db, task, &key, false)?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let text = if ru {
        format!(
            "Наблюдалось {observed} подтверждённых failed handoff в текущей цепочке без принятого результата или проверки заблокированного узла. Runtime не подтверждает, что все стратегии были испробованы. Установите причину и обоснуйте другой подход к оставшейся работе с сохранением исходных требований и проверок."
        )
    } else {
        format!(
            "Observed {observed} confirmed failed handoffs in the current chain without an accepted result or check for the blocked node. The runtime has not established that every strategy was tried. Diagnose the cause and justify a different approach to the remaining work, preserving the original requirements and checks."
        )
    };
    let state = technical_question_tx(
        db,
        task,
        revision,
        "replan_limit_requires_user_input",
        &history,
        &[],
        json!({"stop":"replan_limit_requires_user_input","loop":{"kind":"stop","observed":observed}}),
        &text,
        observed,
        ru,
    )?;
    Ok(json!({"accepted":false,"state":state.as_str(),
        "decision":TECHNICAL_CONSULTATION}))
}

/// Count the concrete native driver stops for this runtime execution.
///
/// `task` is the runtime task id, which is the execution-bound identity used by
/// `runtime_events`; counting by it avoids mixing stops from another execution
/// of the same workspace task.  This value is evidence for the owner-facing
/// question, so it must not be estimated from the replan budget.
pub(crate) fn native_driver_stopped_count(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events
         WHERE task_id=? AND type='NATIVE_DRIVER_STOPPED'
           AND json_extract(payload_json,'$.reason')=?",
        (task, reason),
        |row| row.get(0),
    )?)
}

fn loop_question_actions(details: &Value, reason: &str) -> &'static [&'static str] {
    if details["no_progress"].is_object() {
        &super::no_progress::ACTIONS
    } else if details["path_observation"].is_object() {
        &PATH_OPTIONS
    } else if technical::coordinator_cannot_continue(reason, details) {
        &INTERRUPTION_OPTIONS
    } else {
        question_options(
            interruption_question(details) || details["initial_planning"] == true,
            reason == "goal_not_met",
            false,
        )
        .0
    }
}

/// The answer to a loop question: its option id and the owner's own words. An answer
/// that names no option is the owner's direction (`other_approach`).
fn loop_choice(
    answer: &str,
    retry_only: bool,
    goal_not_met: bool,
    path_question: bool,
) -> (&'static str, String) {
    let first = answer.lines().next().unwrap_or("").trim();
    let rest = answer
        .split_once("\n\n")
        .map(|(_, r)| r.trim().to_owned())
        .unwrap_or_default();
    let (ids, en): (&[&str], &[&str]) = if path_question {
        (&PATH_OPTIONS, &PATH_OPTIONS_EN)
    } else {
        question_options(retry_only, goal_not_met, false)
    };
    let ru: &[&str] = if path_question {
        &PATH_OPTIONS_RU
    } else {
        question_options(retry_only, goal_not_met, true).1
    };
    for (i, id) in ids.iter().enumerate() {
        let number = (i + 1).to_string();
        if first == en[i] || first == ru[i] || first == *id || first == number {
            return (id, rest);
        }
    }
    ("other_approach", answer.trim().to_owned())
}

/// A continuation waiting on its loop question whose question is no longer open: the
/// continuation event, the question id and the answer (`None` when the question was
/// superseded or cancelled), with the time it was answered (unix seconds).
fn loop_answered(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<(i64, Value, Option<(String, i64)>)>> {
    let open: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=? AND state='RECOVERING'
            AND coalesce(blocker,'')='')",
        [task],
        |r| r.get(0),
    )?;
    if !open {
        return Ok(None);
    }
    let Some((event, evidence)) = latest(db, task, "AUTOMATIC_CONTINUATION")? else {
        return Ok(None);
    };
    let Some(question) = evidence["owner_question"].as_str() else {
        return Ok(None);
    };
    let resumed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_RESUMED'
            AND json_extract(payload_json,'$.stop_event')=?)",
        (task, event),
        |r| r.get(0),
    )?;
    // Only the transition the answer made (WAITING_USER to RECOVERING) right after
    // this continuation: a task that moved on by another route is not claimed.
    let answered_now: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events c WHERE c.task_id=?1 AND c.type='TASK_STATE_CHANGED'
            AND c.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_STATE_CHANGED')
            AND c.id>?2
            AND json_extract(c.payload_json,'$.previous')='WAITING_USER'
            AND json_extract(c.payload_json,'$.state')='RECOVERING')",
        (task, event),
        |r| r.get(0),
    )?;
    if resumed || !answered_now {
        return Ok(None);
    }
    let row: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT status,answer_text,answered_at FROM pending_questions WHERE task_id=? AND id=?",
            (task, question),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let answer = match row {
        Some((status, _, _)) if status == "open" => return Ok(None),
        Some((status, Some(text), at)) if status == "answered" => {
            let at = at
                .as_deref()
                .and_then(|a| chrono::DateTime::parse_from_rfc3339(a).ok())
                .map(|t| t.timestamp())
                .unwrap_or_else(unix_now);
            Some((text, at))
        }
        _ => None,
    };
    Ok(Some((event, evidence, answer)))
}

/// The continuation evidence once the owner answered the loop question: the answer
/// (`owner_choice`), the coordinator's instruction for it, and for `retry_later` the
/// wait before the runtime continues.
fn apply_loop_answer(evidence: &mut Value, answer: Option<(String, i64)>) -> Vec<Value> {
    let interruption = interruption_question(evidence);
    let path_question = evidence["path_observation"].is_object();
    let initial_planning = evidence["initial_planning"] == true;
    let (choice, words, at) = match answer {
        Some((text, at)) => {
            let canonical = evidence["authored_option_labels"]
                .as_array()
                .and_then(|labels| {
                    let first = text.lines().next()?.trim();
                    let actions = evidence["authored_option_ids"].as_array()?;
                    let index = labels
                        .iter()
                        .position(|label| label.as_str().map(str::trim) == Some(first))
                        .or_else(|| {
                            actions
                                .iter()
                                .position(|action| action.as_str() == Some(first))
                        })
                        .or_else(|| first.parse::<usize>().ok()?.checked_sub(1))?;
                    let action = actions.get(index)?.as_str()?;
                    let words = text.split_once("\n\n").map_or("", |(_, rest)| rest);
                    Some(format!("{action}\n\n{words}"))
                });
            let (choice, words) =
                if evidence["authored_option_labels"].is_array() && canonical.is_none() {
                    ("other_approach", text.trim().to_owned())
                } else {
                    loop_choice(
                        canonical.as_deref().unwrap_or(&text),
                        interruption || initial_planning,
                        evidence["reason"] == "goal_not_met",
                        path_question,
                    )
                };
            (choice, words, at)
        }
        // A question another authority replaced: continue as on `retry_now`.
        None => ("retry_now", String::new(), unix_now()),
    };
    evidence["owner_choice"] = json!(choice);
    let round = "The owner was asked when the recovery limit was reached";
    let instruction = match choice {
        _ if initial_planning && !words.is_empty() => {
            evidence["owner_direction"] = json!(words);
            format!("The owner added this information after planning stalled: \"{words}\". Apply it to the original request.")
        }
        "other_approach" if initial_planning => "The owner asked for a different approach after planning stalled. Do not repeat the incomplete reply.".to_owned(),
        _ if initial_planning => "The owner authorized another attempt after planning stalled. Do not repeat the incomplete reply.".to_owned(),
        "other_approach" if interruption && !words.is_empty() => {
            evidence["owner_direction"] = json!(words);
            format!("The owner gave this direction after repeated coordinator interruptions: \"{words}\". Continue along it from the retained task state.")
        }
        "other_approach" if interruption => "The owner asked for a different approach after repeated coordinator interruptions. Plan it from the retained task state.".to_owned(),
        _ if interruption => format!("The owner approved another attempt after repeated coordinator interruptions. {}", evidence["instruction"].as_str().unwrap_or(INFRA_NOTE)),
        "other_approach" if !words.is_empty() => {
            evidence["owner_direction"] = json!(words);
            format!("{round} and gave this direction for the remaining work: \"{words}\". Plan the work along it; do not repeat the approaches that failed.")
        }
        "other_approach" => format!("{round} and asked for a different approach. Choose one that none of the failed attempts used."),
        GIT_SETUP_CHOICE => format!("{round} and authorized the runtime to set up Git in the project folder (initialize it when it is in no repository and ignore generated folders) before one re-check. Do not ask the owner to do this setup by hand."),
        "accept_unverified" => format!("{round} and accepted the failure as a disclosed unverified limit. Do not repair it again; finish the remaining work and submit the final result. The runtime lists the limit under Not verified; never report it as passed."),
        _ => format!("{round} and asked to try again: a new round of strategies starts. {}", strategy_instruction("repair")),
    };
    // A verification its environment kept failing: the change is to the verification
    // procedure (`verification_submit`), not to the reviewed work.
    let instruction = match evidence["verification_environment"]["argv"].as_array() {
        Some(_) if evidence["reason"] == "verifier_environment" => format!(
            "{instruction} The runtime's verification command {} kept failing in the verifier's environment ({}), not in the work. {}",
            evidence["verification_environment"]["argv"],
            evidence["verification_environment"]["reason"]
                .as_str()
                .unwrap_or("environment"),
            match choice {
                "accept_unverified" =>
                    "Submit the remaining verification with verification_submit, without that command (an empty list when the owner accepted every command of the plan).",
                "other_approach" =>
                    "Submit a verification procedure the verifier can run (for example without a service its sandbox cannot reach) with verification_submit.",
                _ => "Submit the same verification again with verification_submit.",
            }
        ),
        _ => instruction,
    };
    evidence["instruction"] = json!(instruction);
    if choice == "retry_later" {
        let until = at + RETRY_LATER_SECONDS;
        evidence["not_before"] = json!(until);
        if until > unix_now() {
            return vec![json!({"backoff_until":until})];
        }
    }
    Vec::new()
}

/// Check commands the owner accepted as disclosed unverified limits after a loop
/// question (`LOOP_BROKEN` action `accept_unverified`, `accepted_commands`), since the
/// task was last reopened. A repair plan may leave them out; they stay gaps of the
/// final result (`reconciliation::gaps` reads `LOOP_BROKEN.limits`).
pub fn owner_accepted_commands(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let rows = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='LOOP_BROKEN'
               AND json_extract(payload_json,'$.action')='accept_unverified'
               AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for raw in rows {
        let v: Value = serde_json::from_str(&raw)?;
        out.extend(
            v["accepted_commands"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        );
    }
    Ok(out)
}

/// Record what the owner's loop answer does before the resumed attempt: an accepted
/// failure becomes a disclosed `unverified` limit (`LOOP_BROKEN` action
/// `accept_unverified`, never a pass); any other answer starts a new round of the
/// ladder whose first rung is the resumed attempt.
fn record_loop_answer_tx(db: &Transaction<'_>, task: &str, evidence: &Value) -> CoreResult<()> {
    // The exact owner answer resets this loop's window; it is not another
    // interruption and does not consume a repair rung or waive any verification.
    if interruption_question(evidence) || evidence["initial_planning"] == true {
        return Ok(());
    }
    let Some(choice) = evidence["owner_choice"].as_str() else {
        return Ok(());
    };
    let key = evidence["loop_key"].as_str().unwrap_or_default().to_owned();
    let history = super::loop_guard::history(db, task, &key, false)?;
    if choice == "accept_unverified" {
        let reason = evidence["reason"].as_str().unwrap_or("");
        let failure = domain::owner_readable_blocker(reason, false);
        let commands: Vec<Value> = if reason == "verification_failed" {
            latest(db, task, "VERIFICATION_FAILED")?
                .map(|(_, v)| {
                    v["checks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|c| !(c["complete"] == true && c["exit_code"] == 0))
                        .map(|c| c["argv"].clone())
                        .collect()
                })
                .unwrap_or_default()
        } else if reason == "verifier_environment" {
            // The command the verifier's environment kept failing.
            evidence["verification_environment"]["argv"]
                .as_array()
                .map(|_| vec![evidence["verification_environment"]["argv"].clone()])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut name = format!("Accepted without verification: {failure}");
        if let Some(argv) = commands.first() {
            name.push_str(&format!(" ({argv})"));
        }
        let question = evidence["owner_question"].as_str().unwrap_or("");
        let ru = domain::task_language_tx(db, task)? == "ru";
        let blocker = if ru {
            format!(
                "Владелец принял повторяющийся сбой без проверки после исчерпания лимита восстановления (вопрос {question})."
            )
        } else {
            format!(
                "The owner accepted this repeated failure without verification after the recovery limit was reached (question {question})."
            )
        };
        let limit = json!({"name":name.chars().take(200).collect::<String>(),"outcome":"unverified",
            "blocker":blocker,"source":"runtime"});
        event_tx(
            db,
            task,
            super::loop_guard::BROKEN,
            json!({"key":key,"kind":"stop","action":"accept_unverified","limits":[limit],
                "accepted_commands":commands,"count":history.count,"rungs_used":history.rungs_used,
                "evidence":{"question_id":evidence["owner_question"],"stop":reason}}),
        )?;
    } else {
        event_tx(
            db,
            task,
            super::loop_guard::OBSERVED,
            json!({"key":key,"kind":"stop","node":"","count":history.count,"rungs_used":history.rungs_used,
                "rung":"repair","owner_choice":choice,"question_id":evidence["owner_question"]}),
        )?;
    }
    Ok(())
}

/// A crash or refusal whose effects could not be reconciled becomes a continuation
/// that carries the uncertainty (`uncertain`, `unknown_effects`), for every task.
/// Existing attempt and wait evidence is retained; nothing is replayed. A paused or
/// waiting task, or one with an open wait, keeps its own authority (`false`).
pub fn continue_unsettled_tx(db: &Transaction<'_>, task: &str, reason: &str) -> CoreResult<bool> {
    let (state, _) = domain::task_tx(db, task)?;
    if state.terminal()
        || matches!(state, TaskState::Paused | TaskState::WaitingUser)
        || waits::holds_automatic_continuation(db, task)?
    {
        return Ok(false);
    }
    if held(db, task)? {
        return Ok(true);
    }
    if review_restart::park_tx(db, task, reason)? {
        return Ok(true);
    }
    stop_tx(db, task, reason)?;
    Ok(held(db, task)?)
}

/// Stop reasons that name nothing but an owned process whose exit was not confirmed.
const EXIT_UNCONFIRMED: [&str; 2] = [
    "native_shutdown_unconfirmed",
    "lost_worker_termination_unconfirmed",
];

/// The host settled, with process evidence, the unconfirmed exits that held this task:
/// every owned process is now known to be gone ([`require_processes_gone`]); effects
/// with an unknown outcome are re-verified when the continuation resumes. A RECOVERING task stopped with no recorded reason,
/// with only such an exit as its reason, or paused (`outcome_unknown`) only for one
/// (including the restart's `native_session_outcome_unknown`, recorded only when its
/// processes were unsettled), is then an ordinary interrupted turn and continues like
/// any runtime stop (every task, no cap), never waiving review or verification. An owner
/// pause, a question or wait, or any other unknown outcome keeps its own authority.
/// Returns whether a continuation is now owed.
pub fn exit_settled_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let Some(blocker) = db
        .query_row(
            "SELECT coalesce(blocker,'') FROM runtime_tasks WHERE task_id=? AND state='RECOVERING'",
            [task],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let exit_only = match blocker.as_str() {
        "" => true,
        PAUSED => latest(db, task, "AUTOMATIC_PAUSED")?.is_some_and(|(_, v)| {
            v["pause_kind"] == "outcome_unknown"
                && v["reason"].as_str().is_some_and(|r| {
                    EXIT_UNCONFIRMED.contains(&r) || r == "native_session_outcome_unknown"
                })
        }),
        other => EXIT_UNCONFIRMED.contains(&other),
    };
    if !exit_only
        || waits::holds_automatic_continuation(db, task)?
        || require_processes_gone(db, task).is_err()
    {
        return Ok(false);
    }
    if !blocker.is_empty() {
        domain::state_tx(db, task, TaskState::Recovering, None)?;
    }
    stop_tx(db, task, "native_process_exit_settled")?;
    Ok(owed(db, task)?.is_some())
}

/// Replaces an unlaunched recovery with a route hold. The continuation budget
/// was already charged at the stop; a failed observation never charges it again.
pub fn route_pause_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
    reason: &str,
) -> CoreResult<()> {
    if let Some(owed) = owed(db, task)?.filter(|o| o.event == event && !o.external) {
        let mut details = owed.evidence;
        details["continuation_event"] = json!(event);
        details["process_reason"] = details["reason"].clone();
        details["reason"] = json!(reason);
        details["pause_kind"] = json!("external_blocker");
        event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
        domain::state_tx(db, task, TaskState::Recovering, Some(PAUSED))?;
    }
    Ok(())
}

/// A pause an earlier version recorded for the owner (an exhausted budget or an owner
/// blocker): its owner Resume or Continue still records `AUTOMATIC_CAP_RENEWED`. The
/// runtime resumes such a pause by itself as well ([`owed`]).
pub(super) fn owner_cap(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    let cap = projection(db, task)?
        .filter(|value| {
            matches!(
                value["pause"]["kind"].as_str(),
                Some("continuation_cap" | "owner_blocker")
            )
        })
        .and_then(|value| value["pause"]["eventId"].as_str()?.parse().ok());
    Ok(cap)
}

/// The plan's remaining work waits only for open owner actions or external waits
/// (`parked`: node, class, obstacle id): the task pauses as the runtime's own wait
/// (`pause_kind: obstacle`, `resume_state: EXECUTING`) without cancelling the plan or
/// using a rung of the ladder. [`resume_tx`] continues the same plan once every
/// obstacle closed.
pub(super) fn obstacle_pause_tx(
    db: &Transaction<'_>,
    task: &str,
    parked: &[(String, String, String)],
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    let mut ids: Vec<&str> = parked.iter().map(|p| p.2.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let details = json!({"reason":"obstacle_wait","revision":revision,"pause_kind":OBSTACLE_PAUSE,
        "resume_state":"EXECUTING","obstacles":ids,
        "nodes":parked.iter().map(|p| json!({"node":p.0,"class":p.1,"obstacle":p.2})).collect::<Vec<_>>()});
    event_tx(db, task, "AUTOMATIC_PAUSED", details)?;
    domain::state_tx(db, task, TaskState::Recovering, Some(PAUSED))
}

/// Called by the owning host only, after qualifying the current route. A fresh
/// event identity avoids consuming the wrong recovery after a concurrent control.
pub fn resume_tx(db: &Transaction<'_>, task: &str, event: i64) -> CoreResult<Option<Value>> {
    resume_with_review_snapshot_tx(db, task, event, None)
}

/// The host observes the execution checkout after the coordinator has chosen
/// to replace its paused reviewer. Other strategies need no filesystem snapshot.
pub fn resume_with_review_snapshot_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
    snapshot: Option<&super::completion::EvidenceSnapshot>,
) -> CoreResult<Option<Value>> {
    let Some(owed) = owed(db, task)?.filter(|o| o.event == event) else {
        return Ok(None);
    };
    if owed.evidence["strategy"] == TECHNICAL_CONSULTATION {
        return Ok(None);
    }
    // An obstacle pause resumes only once its owner actions and external waits closed.
    if !owed.waiting.is_empty() {
        return Ok(None);
    }
    if owed.evidence["reason"] == "native_outside_outcome_unknown"
        && (waits::holds_automatic_continuation(db, task)?
            || db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
                [task],
                |row| row.get::<_, bool>(0),
            )?)
    {
        return Ok(None);
    }
    require_processes_gone(db, task)?;
    let mut evidence = owed.evidence;
    if let Some(prior) = evidence["uncertainty"].as_array_mut() {
        effects::retain_current(db, task, prior)?;
    }
    let uncertainty = settle_unknown_effects_tx(db, task)?;
    // Earlier admissions may already have settled receipts as unknown. They
    // no longer appear in the query, but still need coordinator verification.
    if !uncertainty.is_empty() {
        if let Some(prior) = evidence["uncertainty"].as_array_mut() {
            // The same command may still be unresolved at resume. Preserve a
            // changed receipt or binding, but carry identical evidence once.
            let mut fresh = uncertainty;
            let carried: std::collections::HashSet<_> = prior.iter().collect();
            fresh.retain(|item| !carried.contains(item));
            prior.extend(fresh);
        } else {
            evidence["uncertainty"] = Value::Array(uncertainty);
        }
    }
    let effects_known = evidence["uncertainty"].as_array().is_none_or(Vec::is_empty);
    record_loop_answer_tx(db, task, &evidence)?;
    // A plan parked behind an obstacle continues where it stopped: the parked nodes
    // are retried at once and the coordinator is not called. Effects with an unknown
    // outcome, or a plan that changed meanwhile, go back to the coordinator instead.
    let (_, revision) = domain::task_tx(db, task)?;
    let interrupted = review_restart::ending(db, task, event, revision, &evidence)?;
    // The admission snapshot may predate a terminal command receipt. Preserve
    // its original event, but present only the freshly reconciled commands.
    if evidence["unknown_effects"].as_array().is_some_and(|items| {
        items.iter().all(|item| {
            matches!(
                item["operation"].as_str(),
                Some("command_run" | "outside_command")
            )
        })
    }) {
        evidence.as_object_mut().unwrap().remove("unknown_effects");
    }
    if let Some(failure) = interrupted {
        if effects_known && interrupted_review::offer_tx(db, task, &failure)? {
            // The new scoped decision is now owed. No worker runs on this receipt.
            return Ok(None);
        }
        // An older review may have no checkout binding, or an earlier command
        // may still require reconciliation. Give the main coordinator those facts.
        evidence["worker_ending"] = failure;
        evidence["instruction"] = json!("Continue from the interrupted review and retained results. Reconcile any uncertain effects before deciding the remaining work. Independent review is still required.");
    }
    if evidence["strategy"] == RESUME_REVIEW {
        let authorized = evidence["strategy_owner"] == "coordinator"
            && matches!(
                evidence["reason"].as_str(),
                Some("owner_paused" | "runtime_restart")
            )
            && evidence["consultation_event"].is_i64()
            && evidence["revision"] == revision
            && effects_known;
        let resumed = match snapshot {
            Some(snapshot) if authorized => {
                interrupted_review::apply_tx(db, task, &evidence, snapshot)?
            }
            _ => false,
        };
        if resumed {
            evidence["resume"] = json!("reviewing");
        } else {
            domain::settle_recovery_tx(db, task, TaskState::Planning)?;
            evidence["resume_review_withdrawn"] = json!(true);
            evidence["instruction"] = json!("Reconcile the current inputs and remaining review. The previous review binding could not be confirmed.");
        }
    } else if evidence["strategy"] == TARGETED_REPAIR {
        let packet = &evidence["review_recovery"];
        let current = evidence["strategy_owner"] == "coordinator"
            && matches!(
                evidence["reason"].as_str(),
                Some("review_cycle_limit" | super::review::FINDINGS_DECISION)
            )
            && evidence["revision"] == revision
            && effects_known
            && evidence["consultation_event"].is_i64();
        // The packet digest includes the owner input window, plan and review.
        if current
            && super::review::apply_targeted_recovery_tx(
                db,
                task,
                revision,
                packet,
                evidence["reason"].as_str().unwrap_or_default(),
                evidence["consultation_guidance"]
                    .as_str()
                    .unwrap_or_default(),
            )?
        {
            evidence["resume"] = json!("execution");
        } else {
            domain::settle_recovery_tx(db, task, TaskState::Planning)?;
            evidence["instruction"] = json!("The reviewed inputs or effect evidence changed. Reconcile them before revising the current plan. The earlier targeted repair was not dispatched.");
            evidence["targeted_repair_withdrawn"] = json!(true);
            evidence
                .as_object_mut()
                .unwrap()
                .remove("consultation_guidance");
        }
    } else if let Some((phase, resume)) = evidence["resume_unchanged_phase"]
        .as_str()
        .filter(|_| effects_known && evidence["revision"] == revision)
        .and_then(|state| match state {
            "PLAN_READY" => Some((TaskState::PlanReady, "plan_ready")),
            "EXECUTING" => Some((TaskState::Executing, "execution")),
            "REVIEWING" => Some((TaskState::Reviewing, "reviewing")),
            "VERIFYING" => Some((TaskState::Verifying, "verifying")),
            "RECONCILING" => Some((TaskState::Reconciling, "reconciling")),
            "ANSWER_READY" => Some((TaskState::AnswerReady, "answer_ready")),
            _ => None,
        })
    {
        domain::settle_recovery_tx(db, task, phase)?;
        evidence["resume"] = json!(resume);
    } else if evidence["pause_kind"] == OBSTACLE_PAUSE
        && matches!(
            evidence["resume_state"].as_str(),
            Some("EXECUTING")
                | Some("PLAN_READY")
                | Some("ANSWER_READY")
                | Some("REVIEWING")
                | Some("VERIFYING")
                | Some("RECONCILING")
        )
        && matches!(
            evidence["owner_choice"].as_str(),
            None | Some("retry_now") | Some("retry_later") | Some(GIT_SETUP_CHOICE)
        )
        && evidence["revision"] == revision
        && effects_known
    {
        let retried = obstacles::retry_unblocked_tx(db, task)?;
        // A review parked behind checkout drift runs again in REVIEWING; when it could
        // not be retried, the coordinator plans instead of an empty review stage.
        let review = evidence["resume_review"].as_str().map(str::to_owned);
        match review {
            Some(review) if retried.contains(&review) => {
                domain::settle_recovery_tx(db, task, TaskState::Reviewing)?;
                evidence["resume"] = json!("execution");
            }
            Some(_) => {
                domain::settle_recovery_tx(db, task, TaskState::Planning)?;
                evidence["strategy"] = json!("retry_unblocked");
                evidence["instruction"] = json!(strategy_instruction("retry_unblocked"));
            }
            None => match evidence["resume_state"].as_str() {
                Some("PLAN_READY") => {
                    domain::settle_recovery_tx(db, task, TaskState::PlanReady)?;
                    evidence["resume"] = json!("plan_ready");
                }
                Some("REVIEWING") => {
                    domain::settle_recovery_tx(db, task, TaskState::Reviewing)?;
                    evidence["resume"] = json!("reviewing");
                }
                Some("VERIFYING") => {
                    domain::settle_recovery_tx(db, task, TaskState::Verifying)?;
                    evidence["resume"] = json!("verifying");
                }
                Some("ANSWER_READY") => {
                    domain::settle_recovery_tx(db, task, TaskState::AnswerReady)?;
                    evidence["resume"] = json!("answer_ready");
                }
                Some("RECONCILING") => {
                    domain::settle_recovery_tx(db, task, TaskState::Reconciling)?;
                    evidence["resume"] = json!("reconciling");
                }
                _ => {
                    domain::settle_recovery_tx(db, task, TaskState::Executing)?;
                    evidence["resume"] = json!("execution");
                }
            },
        }
        evidence["retried"] = json!(retried);
    } else {
        domain::settle_recovery_tx(db, task, TaskState::Planning)?;
        if evidence["pause_kind"] == OBSTACLE_PAUSE {
            evidence["strategy"] = json!("retry_unblocked");
            evidence["instruction"] = json!(strategy_instruction("retry_unblocked"));
        }
    }
    event_tx(
        db,
        task,
        "AUTOMATIC_RESUMED",
        json!({"stop_event":event,"evidence":evidence}),
    )?;
    Ok(Some(evidence))
}

/// Check the retained processes and dispatched effects before handing the folder to more work.
pub fn require_settled_execution(db: &Connection, task: &str) -> CoreResult<()> {
    require_processes_gone(db, task)?;
    effects::require(db, task, Purpose::Boot)
}

/// Every owned engine session of the task is confirmed gone (the host settled it
/// with process evidence). Until then the runtime waits; it never asks the owner.
pub fn require_processes_gone(db: &Connection, task: &str) -> CoreResult<()> {
    if has_live_processes(db, task)? {
        return Err(CoreError::Refused("lost_worker_termination_unconfirmed"));
    }
    Ok(())
}

fn has_live_processes(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=? AND status!='terminated')
         OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND state!='released')",
        (task, task),
        |r| r.get(0),
    )?)
}

pub(super) fn require_known_effects(db: &Connection, task: &str) -> CoreResult<()> {
    effects::require(db, task, Purpose::Replay)
}

/// Continuations of the same stop as the newest one (its loop key) since the owner
/// last changed the situation ([`super::loop_guard::window_start`]); an accepted plan
/// or a resumed continuation does not reset it, so a plan-then-fail cycle is spaced
/// out too. A continuation recorded before stops had keys counts as before: since
/// the task last made progress or the owner last spoke. The host spaces a
/// continuation by this count (no cap, only a growing delay), so an engine that keeps
/// failing at once is retried at a bounded rate instead of in a tight loop.
pub fn idle_continuations(db: &Connection, task: &str) -> CoreResult<i64> {
    let key: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.loop_key') FROM runtime_events
             WHERE task_id=? AND type='AUTOMATIC_CONTINUATION' ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(key) = key {
        let since = super::loop_guard::window_start(db, task, &key, false)?;
        return Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_CONTINUATION'
               AND json_extract(payload_json,'$.loop_key')=? AND id>?",
            (task, &key, since),
            |r| r.get(0),
        )?);
    }
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_CONTINUATION'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
            ('PLAN_ACCEPTED','REVIEW_STARTED','VERIFICATION_PASSED','USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED')),0)",
        [task],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod owner_reason_tests {
    use super::*;

    fn goal_guard_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL,
                type TEXT NOT NULL,
                payload_json TEXT NOT NULL
             );",
        )
        .unwrap();
        db
    }

    #[test]
    fn repeated_goal_set_survives_plan_revisions() {
        let db = goal_guard_db();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','REVIEW_GOAL_NOT_MET',?)",
            [json!({"revision":75,"undelivered":[{"id":"b"},{"id":"a"}]}).to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','PLAN_ACCEPTED',?)",
            [json!({"revision":76}).to_string()],
        )
        .unwrap();
        let evidence = repeated_goal_not_met(&db, "t", &[json!({"id":"a"}), json!({"id":"b"})])
            .unwrap()
            .expect("same missing outcomes must be recognized");
        assert_eq!(evidence["rule"], "same_undelivered_outcomes");
        assert_eq!(evidence["prior_event"], 1);
    }

    #[test]
    fn owner_steering_and_changed_outcomes_reset_the_guard() {
        let db = goal_guard_db();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','REVIEW_GOAL_NOT_MET',?)",
            [json!({"undelivered":[{"id":"a"},{"id":"b"}]}).to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','USER_STEERING','{}')",
            [],
        )
        .unwrap();
        assert!(
            repeated_goal_not_met(&db, "t", &[json!({"id":"a"}), json!({"id":"b"})])
                .unwrap()
                .is_none()
        );
        assert!(
            repeated_goal_not_met(&db, "t", &[json!({"id":"a"}), json!({"id":"c"})])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn withdrawn_targeted_repair_is_not_counted_as_another_strategy() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT);
               INSERT INTO runtime_events VALUES (1,'t','AUTOMATIC_CONTINUATION','{"strategy":"escalate_route"}');"#,
        )
        .unwrap();
        db.execute_batch(
            r#"INSERT INTO runtime_events VALUES
               (2,'t','AUTOMATIC_CONTINUATION','{"strategy":"targeted_repair"}'),
               (3,'t','AUTOMATIC_RESUMED','{"evidence":{"strategy":"targeted_repair","loop_key":"k"}}'),
               (4,'t','AUTOMATIC_RESUMED','{"evidence":{"strategy":"targeted_repair","loop_key":"k","targeted_repair_withdrawn":true}}');"#,
        )
        .unwrap();
        let history = super::super::loop_guard::History {
            key: "k".into(),
            count: 2,
            rungs_used: vec![],
            breaks: 0,
            events: vec![],
            since: 0,
        };
        assert_eq!(
            tried_strategies(&db, "t", &history, false).unwrap(),
            ["targeted review repair"]
        );
    }

    #[test]
    fn question_attempt_uses_literal_max_suffix_after_gaps() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT);
             CREATE TABLE pending_questions(task_id TEXT, dedup_key TEXT);",
        )
        .unwrap();
        let key = "a_%literal";
        db.execute(
            "INSERT INTO pending_questions(task_id,dedup_key) VALUES (?,?), (?,?)",
            (
                "task",
                format!("runtime:loop:{key}:2"),
                "task",
                format!("runtime:loop:{key}:5"),
            ),
        )
        .unwrap();
        assert_eq!(question_attempt(&db, "task", key).unwrap(), 6);
    }

    #[test]
    fn planning_retry_keeps_attached_direction_and_delay() {
        let at = unix_now();
        for choice in ["retry_now", "retry_later", "other_approach"] {
            let mut evidence = json!({"initial_planning": true});
            let backoff = apply_loop_answer(
                &mut evidence,
                Some((format!("{choice}\n\nUse the saved measurement."), at)),
            );
            assert_eq!(evidence["owner_choice"], choice);
            assert_eq!(evidence["owner_direction"], "Use the saved measurement.");
            assert!(evidence["instruction"]
                .as_str()
                .unwrap()
                .contains("Use the saved measurement."));
            if choice == "retry_later" {
                assert_eq!(evidence["not_before"], at + RETRY_LATER_SECONDS);
                assert_eq!(backoff.len(), 1);
            } else {
                assert!(backoff.is_empty());
            }
        }
    }

    /// 2026-11-25: a review blocked because no model had Review in its preferred
    /// work showed as a reason the app "cannot describe".
    #[test]
    fn a_review_route_block_reads_as_its_own_owner_reason() {
        let review = json!({"reason":NO_MODEL_LISTED_FOR_WORK_KIND,
            "worker_route":{"work_kind_block":{"work_kind":"review","target_tier":"light"}}});
        assert_eq!(owner_reason(&review), NO_MODEL_LISTED_FOR_REVIEW);
        let other = json!({"reason":NO_MODEL_LISTED_FOR_WORK_KIND,
            "worker_route":{"work_kind_block":{"work_kind":"operations"}}});
        assert_eq!(owner_reason(&other), NO_MODEL_LISTED_FOR_WORK_KIND);
        assert_eq!(
            owner_reason(&json!({"reason":"engine_unavailable"})),
            "engine_unavailable"
        );
    }
}

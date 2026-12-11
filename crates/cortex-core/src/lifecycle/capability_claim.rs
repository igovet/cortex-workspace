//! A worker's claim that a capability is missing, checked against what the runtime
//! observed in the same attempt.
//!
//! Owner store 2026-12-11: three consecutive execution attempts read files for about a
//! minute, wrote nothing and submitted `assignment_outcome: failed` with blocker
//! `tool_unavailable` ("Execution capacity"; "no technical access refusal was
//! observed"). No tool had failed, yet each result was accepted and the coordinator
//! replanned the whole task three times. A capability blocker now needs an observed
//! failure of the same attempt: a failed tool call, a denied or cancelled permission,
//! a command diagnostic or failed command, a resource or write-conflict wait, an
//! access request or a failed check cited in the result. Without one, `result_submit`
//! is refused with [`UNOBSERVED_CODE`] and the session continues; after
//! [`REFUSAL_LIMIT`] such refusals in one attempt the result is accepted as before, so
//! nothing loops.
use crate::CoreResult;
use rusqlite::Connection;
use serde_json::{json, Value};

/// The correctable `result_submit` refusal of an evidence-free capability blocker.
pub const UNOBSERVED_CODE: &str = "capability_blocker_unobserved";
/// Refusals of [`UNOBSERVED_CODE`] per attempt before the claim is accepted as is.
pub const REFUSAL_LIMIT: i64 = 2;
/// Blocker kinds that claim a tool, operation or host capability is missing.
pub const CAPABILITY_BLOCKERS: [&str; 1] = ["tool_unavailable"];

/// Whether `result` is a failed assignment the worker explains with a missing
/// capability of its own (not a blocker the runtime derived).
pub fn capability_claim(result: &Value) -> bool {
    result["assignment_outcome"] == "failed"
        && result["blocker"]["derived"].is_null()
        && result["blocker"]["kind"]
            .as_str()
            .is_some_and(|kind| CAPABILITY_BLOCKERS.contains(&kind))
}

/// Whether the result itself cites a failed check: its receipt is the observation.
fn cites_failed_check(result: &Value) -> bool {
    result["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|check| check["outcome"] == "failed")
}

/// Whether the runtime observed any failure, refusal, denial or wait in `attempt` of
/// `assignment`: a failed tool call the engine reported (other than `result_submit`
/// itself), a permission the runtime or the owner denied or cancelled, a command
/// diagnostic, a command that failed or exited nonzero, an access request, a
/// resource wait or a write-conflict wait.
pub fn observed_failure_tx(
    db: &Connection,
    task: &str,
    attempt: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let channels = "SELECT channel_id FROM trusted_channels WHERE task_id=?1 AND attempt_id=?2";
    let sql = format!(
        "SELECT
          EXISTS(SELECT 1 FROM host_updates u JOIN acp_host_sessions s ON s.session_id=u.session_id
            WHERE s.task_id=?1 AND json_valid(u.update_json)
              AND json_extract(u.update_json,'$.toolCallId')>=?2||':'
              AND json_extract(u.update_json,'$.toolCallId')<?2||';'
              AND json_extract(u.update_json,'$.status')='failed'
              AND coalesce(json_extract(u.update_json,'$.rawInput.tool'),'')<>'result_submit'
              AND coalesce(json_extract(u.update_json,'$._meta.cortexToolFailure.code'),'')<>'{code}'
              AND NOT EXISTS(SELECT 1 FROM host_updates a WHERE a.session_id=u.session_id AND json_valid(a.update_json)
                AND json_extract(a.update_json,'$.toolCallId')=json_extract(u.update_json,'$.toolCallId')
                AND json_extract(a.update_json,'$.title') LIKE '%result_submit%'))
          OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1
            AND e.type IN ('NATIVE_PERMISSION_CANCELLED','NATIVE_PERMISSION_AUTO_DENIED','NATIVE_COMMAND_DIAGNOSTIC','NATIVE_SESSION_START_FAILED')
            AND json_extract(e.payload_json,'$.channel_id') IN ({channels}))
          OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.type='NATIVE_PERMISSION_DECIDED'
            AND json_extract(e.payload_json,'$.channel_id') IN ({channels})
            AND (json_extract(e.payload_json,'$.outcome.outcome')='cancelled'
              OR coalesce(json_extract(e.payload_json,'$.outcome.optionId'),'') IN ('cancel','deny')
              OR coalesce(json_extract(e.payload_json,'$.outcome.optionId'),'') LIKE 'reject%'))
          OR EXISTS(SELECT 1 FROM runtime_events st JOIN runtime_events f ON f.task_id=st.task_id
              AND f.type='NATIVE_COMMAND_FINISHED' AND f.id>st.id
              AND coalesce(json_extract(f.payload_json,'$.receipt.tool_call_ref'),json_extract(f.payload_json,'$.ref'))
                =json_extract(st.payload_json,'$.ref')
            WHERE st.task_id=?1 AND st.type='NATIVE_COMMAND_STARTED'
              AND json_extract(st.payload_json,'$.channel_id') IN ({channels})
              AND (coalesce(json_extract(f.payload_json,'$.receipt.observation.exit_code'),0)<>0
                OR json_extract(f.payload_json,'$.receipt.observation.failure') IS NOT NULL
                OR json_extract(f.payload_json,'$.receipt.observation.cause') IS NOT NULL))
          OR EXISTS(SELECT 1 FROM runtime_requests r WHERE r.task_id=?1 AND r.actor IN ({channels})
            AND (r.operation='access_request'
              OR r.operation IN ('command_run','outside_command','command_wait','verification_command','external_call')
                AND (coalesce(json_extract(r.result_json,'$.failure'),json_extract(r.result_json,'$.receipt.failure'),
                       json_extract(r.result_json,'$.reply.structuredContent.failure')) IS NOT NULL
                  OR coalesce(json_extract(r.result_json,'$.receipt.exit_code'),json_extract(r.result_json,'$.exit_code'),0)<>0
                  OR json_extract(r.result_json,'$.receipt.result.isError')=1)))
          OR EXISTS(SELECT 1 FROM runtime_events w WHERE w.task_id=?1 AND w.type='NATIVE_RESOURCE_WAITING'
            AND json_extract(w.payload_json,'$.assignment_ref')=?3)
          OR EXISTS(SELECT 1 FROM runtime_events w WHERE w.task_id=?1 AND w.type='NATIVE_WRITE_CONFLICT_WAITING'
            AND json_extract(w.payload_json,'$.node')=(SELECT node_id FROM runtime_nodes WHERE task_id=?1 AND assignment_ref=?3)
            AND w.id>coalesce((SELECT max(id) FROM runtime_events c WHERE c.task_id=?1 AND c.type='ASSIGNMENT_CREATED'
              AND json_extract(c.payload_json,'$.assignment_ref')=?3),0))",
        code = UNOBSERVED_CODE,
    );
    Ok(db.query_row(&sql, (task, attempt, assignment), |r| r.get(0))?)
}

/// The [`UNOBSERVED_CODE`] refusals already recorded for `attempt`.
pub fn refusals_tx(db: &Connection, task: &str, attempt: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
         AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.code')=?",
        (task, attempt, UNOBSERVED_CODE),
        |r| r.get(0),
    )?)
}

/// Whether `result_submit` refuses `result` of an execution attempt: a capability
/// blocker with no observed failure of that attempt, below [`REFUSAL_LIMIT`].
/// `observed_elsewhere` carries a refusal the service saw on the channel but did not
/// retain (a refused tool call of the attempt).
pub fn refuse_tx(
    db: &Connection,
    task: &str,
    attempt: &str,
    assignment: &str,
    result: &Value,
    observed_elsewhere: bool,
) -> CoreResult<bool> {
    if !capability_claim(result) || cites_failed_check(result) || observed_elsewhere {
        return Ok(false);
    }
    if refusals_tx(db, task, attempt)? >= REFUSAL_LIMIT {
        return Ok(false);
    }
    Ok(!observed_failure_tx(db, task, attempt, assignment)?)
}

/// The engine and model of each failed execution attempt since the task was last
/// reopened whose capability blocker had no observed failure: the retry of a node
/// prefers another model (and preferably another engine) when one is eligible.
pub fn unobserved_routes_tx(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let rows = db
        .prepare(
            "SELECT json_extract(f.payload_json,'$.assignment_ref'),json_extract(f.payload_json,'$.attempt_id'),
                json_extract(f.payload_json,'$.result'),
                json_extract(s.payload_json,'$.route_engine'),json_extract(s.payload_json,'$.model')
             FROM runtime_events f JOIN runtime_events s ON s.task_id=f.task_id AND s.type='NATIVE_ROUTE_SELECTED'
               AND json_extract(s.payload_json,'$.assignment_ref')=json_extract(f.payload_json,'$.assignment_ref')
             WHERE f.task_id=?1 AND f.type='WORKER_FAILED'
               AND json_extract(f.payload_json,'$.result.blocker.kind') IN ('tool_unavailable')
               AND f.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
             ORDER BY f.id DESC LIMIT 16",
        )?
        .query_map([task], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut routes: Vec<Value> = Vec::new();
    for (assignment, attempt, result, engine, model) in rows {
        let (Some(assignment), Some(attempt), Some(result), Some(model)) =
            (assignment, attempt, result, model)
        else {
            continue;
        };
        let result: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
        if !capability_claim(&result)
            || cites_failed_check(&result)
            || observed_failure_tx(db, task, &attempt, &assignment)?
        {
            continue;
        }
        let route = json!({"engine":engine,"model":model,"reason":"capability_blocker_unobserved"});
        if !routes
            .iter()
            .any(|r| r["engine"] == route["engine"] && r["model"] == route["model"])
        {
            routes.push(route);
        }
    }
    Ok(routes)
}

//! The no-progress guard for failed runtime verification.
//!
//! A failed verification normally sends the task back to planning. When the same
//! check fails again on the very same project state, another plan cannot change the
//! outcome (the check waits for something outside the task, or the work does not touch
//! what it tests), and every extra cycle only spends workers, reviews and verification
//! runs. The runtime therefore decides, from its own records and never from model
//! prose, when to stop replanning and ask the owner:
//!
//! - `same_state`: the failing commands and failure scenarios equal those of an earlier
//!   failed verification since the owner's last input and both runs observed the same
//!   checkout digest;
//! - `cycle_cap`: [`MAX_CYCLES`] consecutive failed verifications since the owner's last
//!   input failed the same commands with the same failure scenarios, whatever the
//!   checkout digest did (a snapshot the runtime could not take, or only the task's own
//!   probe files changing, never counts as progress).
//!
//! A `failure_key` never takes part: it changes with every plan. Detection records
//! `VERIFICATION_NO_PROGRESS` and stops the task through the `verification_no_progress`
//! stop, which asks the owner at once (the coordinator words the question; the options
//! are the runtime's: [`ACTIONS`]).
use super::{domain, event_tx};
use crate::CoreResult;
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// The event the runtime records when it stops replanning a repeating failure.
pub const EVENT: &str = "VERIFICATION_NO_PROGRESS";
/// The stop reason the guard raises.
pub const BLOCKER: &str = "verification_no_progress";
/// The owner's options, in order: wait for something outside (the task pauses until the
/// owner resumes it), one more automatic cycle, or close the task as it is.
pub const ACTIONS: [&str; 3] = ["pause", "retry_once", "close_as_is"];
/// Consecutive failed verifications with the same commands and scenarios after which the
/// runtime stops replanning, however the checkout digest moved. It is the backstop for a
/// project state the runtime cannot compare; it leaves the strategy ladder (three direct
/// repairs, then its first rung) its turn before the owner is asked.
pub const MAX_CYCLES: usize = 5;

struct Failure {
    id: i64,
    commands: BTreeSet<String>,
    digest: Option<String>,
    scenarios: BTreeSet<String>,
}

fn failure(id: i64, payload: &Value) -> Failure {
    let argvs = super::completion::unresolved_commands(payload, &Value::Null);
    let commands = argvs
        .iter()
        .filter_map(Value::as_array)
        .map(|argv| {
            argv.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|command| !command.is_empty())
        .collect();
    let scenarios = payload["failure_scenarios"]
        .as_array()
        .into_iter()
        .flatten()
        .map(Value::to_string)
        .collect();
    Failure {
        id,
        commands,
        digest: payload["observed_checkout_digest"]
            .as_str()
            .filter(|digest| !digest.is_empty())
            .map(str::to_owned),
        scenarios,
    }
}

/// The owner's newest input that can change the situation: a reopen, steering, a
/// renewed automatic budget, or an answer to a question. The one exception is the
/// owner's "Try once more" to this guard's own question, which keeps the earlier
/// failures in view so that exactly one more cycle runs before the guard asks again.
fn window_start(db: &Connection, task: &str) -> CoreResult<i64> {
    let mut start: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
           AND type IN ('TASK_REOPENED','USER_STEERING','AUTOMATIC_CAP_RENEWED')",
        [task],
        |r| r.get(0),
    )?;
    let answers = db
        .prepare(
            "SELECT id,json_extract(payload_json,'$.question_id'),
                    json_extract(payload_json,'$.selected_option_index'),type
             FROM runtime_events WHERE task_id=? AND id>?
               AND type IN ('USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED') ORDER BY id",
        )?
        .query_map((task, start), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, question, selected) in answers {
        if retry_once(db, task, question.as_deref(), selected)? {
            continue;
        }
        start = start.max(id);
    }
    Ok(start)
}

fn retry_once(
    db: &Connection,
    task: &str,
    question: Option<&str>,
    selected: Option<i64>,
) -> CoreResult<bool> {
    let (Some(question), Some(selected)) = (question, selected) else {
        return Ok(false);
    };
    let ids: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.option_ids') FROM runtime_events
             WHERE task_id=?1 AND type='USER_QUESTION_REQUESTED'
               AND json_extract(payload_json,'$.question_id')=?2
               AND json_type(payload_json,'$.no_progress')='object' ORDER BY id DESC LIMIT 1",
            (task, question),
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let ids: Vec<String> = ids
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    Ok(usize::try_from(selected)
        .ok()
        .and_then(|index| ids.get(index))
        .is_some_and(|action| action == "retry_once"))
}

/// Whether the owner already deferred this task once until something outside changes
/// (an answer whose option carried `after: pause`). The runtime records it so the
/// owner's question can recommend the pause outcome.
fn external_wait(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='OWNER_ANSWER_DEFERRED'
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
        [task],
        |r| r.get(0),
    )?)
}

/// The evidence of a repeating failure for the verification failure `current`
/// (`VERIFICATION_FAILED` event id), or `None` when the task made progress.
pub fn detect(db: &Connection, task: &str, current: i64) -> CoreResult<Option<Value>> {
    let since = window_start(db, task)?;
    let rows = db
        .prepare(
            "SELECT id,payload_json FROM runtime_events
             WHERE task_id=? AND type='VERIFICATION_FAILED' AND id>? AND id<=? ORDER BY id",
        )?
        .query_map((task, since, current), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut failures = Vec::with_capacity(rows.len());
    for (id, raw) in rows {
        failures.push(failure(id, &serde_json::from_str(&raw)?));
    }
    let Some(now) = failures.last().filter(|f| f.id == current) else {
        return Ok(None);
    };
    if now.commands.is_empty() {
        return Ok(None);
    }
    let earlier = &failures[..failures.len() - 1];
    let same_state: Vec<&Failure> = earlier
        .iter()
        .filter(|f| {
            f.commands == now.commands
                && f.scenarios == now.scenarios
                && f.digest.is_some()
                && f.digest == now.digest
        })
        .collect();
    let tail: Vec<&Failure> = failures
        .iter()
        .rev()
        .take(MAX_CYCLES)
        .filter(|f| f.commands == now.commands && f.scenarios == now.scenarios)
        .collect();
    let (rule, matched): (&str, Vec<&Failure>) = if !same_state.is_empty() {
        let mut matched = same_state;
        matched.push(now);
        ("same_state", matched)
    } else if failures.len() >= MAX_CYCLES && tail.len() == MAX_CYCLES {
        ("cycle_cap", tail.into_iter().rev().collect())
    } else {
        return Ok(None);
    };
    let digests: BTreeSet<&str> = matched.iter().filter_map(|f| f.digest.as_deref()).collect();
    Ok(Some(json!({
        "rule":rule,
        "failure_event":current,
        "failures":matched.iter().map(|f| f.id).collect::<Vec<_>>(),
        "cycles":failures.len(),
        "commands":now.commands,
        "digest":now.digest,
        "digests":digests,
        "since":since,
        "external_wait":external_wait(db, task)?,
        "revision":domain::task_tx(db, task)?.1,
    })))
}

/// Check the verification failure `failure_event` and, on a repeat, stop replanning:
/// record `VERIFICATION_NO_PROGRESS` and raise the `verification_no_progress` stop,
/// which asks the owner. Returns whether the guard stopped the task; the caller then
/// plans nothing.
pub fn guard_tx(db: &Transaction<'_>, task: &str, failure_event: i64) -> CoreResult<bool> {
    let Some(evidence) = detect(db, task, failure_event)? else {
        return Ok(false);
    };
    event_tx(db, task, EVENT, evidence)?;
    domain::stop_tx(db, task, BLOCKER)?;
    Ok(true)
}

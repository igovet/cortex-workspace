//! The no-progress guard for failed runtime verification.
//!
//! A failed verification normally sends the task back to planning. When the same
//! check fails again on the very same project state, another plan cannot change the
//! outcome (the check waits for something outside the task, or the work does not touch
//! what it tests), and every extra cycle only spends workers, reviews and verification
//! runs. The runtime therefore decides, from its own records and never from model
//! prose, when to stop replanning and pause the task itself with its report:
//!
//! - `same_state`: the failing commands and failure scenarios equal those of an earlier
//!   failed verification since the owner's last input and both runs observed the same
//!   checkout digest;
//! - `cycle_cap`: [`MAX_CYCLES`] consecutive failed verifications since the owner's last
//!   input failed the same commands with the same failure scenarios, whatever the
//!   checkout digest did (a snapshot the runtime could not take, or only the task's own
//!   probe files changing, never counts as progress).
//!
//! - `set_cycle`: [`MAX_SET_CYCLES`] consecutive failed verifications since the owner's last
//!   input drew only on two or three failure signatures (commands plus scenarios), each
//!   seen at least twice (an A,B,A,B alternation of two failing checks), whatever the
//!   checkout digest did. The same alternation on an unchanged checkout is already
//!   `same_state`.
//!
//! A check that records no argv (a diagnosis or an outcome binding) is identified by its
//! name (`check:<name>`), so it is guarded like a command. The owner's input resets the
//! window only when it can change the situation (see [`window_start`]).
//!
//! A `failure_key` never takes part: it changes with every plan. Detection records
//! `VERIFICATION_NO_PROGRESS` and stops the task through the `verification_no_progress`
//! stop, which the runtime ends at once with its own pause and report
//! (`runtime_pause`); no consultation and no owner question. The owner's Resume runs
//! exactly one more cycle (the earlier failures stay in the window); a message is new
//! steering and starts a new window. [`ACTIONS`] remain the answers of a guard question
//! an earlier version left open.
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
/// Failed verifications, drawn from at most [`MAX_SET_SIGNATURES`] distinct failure
/// signatures that each repeat, after which the runtime stops replanning.
pub const MAX_SET_CYCLES: usize = 6;
/// The most distinct failure signatures the `set_cycle` rule treats as one repeating set.
pub const MAX_SET_SIGNATURES: usize = 3;

// Compare the exact argv, including empty arguments and whitespace. The
// human-readable command in the pause report cannot identify a check.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    Command(Vec<String>),
    Named(String),
}

struct Failure {
    id: i64,
    commands: BTreeSet<Check>,
    digest: Option<String>,
    scenarios: BTreeSet<String>,
}

/// The identity of a failing check that records no argv: `check:<name>`, from its name,
/// check or kind field, else its id.
fn named_check(check: &Value) -> Option<String> {
    ["name", "check", "kind", "id"]
        .iter()
        .find_map(|key| {
            check[*key]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|name| format!("check:{name}"))
}

fn failure(id: i64, payload: &Value) -> Failure {
    let argvs = super::completion::unresolved_commands(payload, &Value::Null);
    let named = payload["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["argv"].as_array().is_none_or(|a| a.is_empty()))
        .filter(|c| c["exit_code"] != 0 || c["complete"] != true)
        .map(|c| named_check(c).unwrap_or_else(|| "check:unnamed".to_owned()))
        .chain(
            payload["check"]
                .as_str()
                .map(|n| format!("check:{}", n.trim())),
        );
    let commands = argvs
        .iter()
        .filter_map(Value::as_array)
        .filter(|argv| !argv.is_empty())
        .filter_map(|argv| {
            argv.iter()
                .map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .map(Check::Command)
        .chain(named.map(Check::Named))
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
/// renewed automatic budget, or an answer that carries something new. An answer to the
/// guard's own question counts, except the owner's "Try once more", which keeps the
/// earlier failures in view so that exactly one more cycle runs before the guard asks
/// again. An answer to any other question counts only when it is free text (the owner's
/// own words are steering) or a typed `retry*` choice; picking one of the offered options
/// of an ordinary question (a branch, a name) changes nothing for a failing check.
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
        if !changes_something(db, task, question.as_deref(), selected)? {
            continue;
        }
        start = start.max(id);
    }
    Ok(start)
}

/// Whether the owner's answer to `question` can change a failing check's outcome. The
/// guard's own question and free text always can; an option picked from an ordinary
/// question cannot unless its typed id is a retry. An unknown question counts, as before.
fn changes_something(
    db: &Connection,
    task: &str,
    question: Option<&str>,
    selected: Option<i64>,
) -> CoreResult<bool> {
    let Some(question) = question else {
        return Ok(true);
    };
    let asked: Option<(Option<String>, bool)> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.option_ids'),
                    coalesce(json_type(payload_json,'$.no_progress')='object',0)
             FROM runtime_events WHERE task_id=?1 AND type='USER_QUESTION_REQUESTED'
               AND json_extract(payload_json,'$.question_id')=?2 ORDER BY id DESC LIMIT 1",
            (task, question),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if asked.as_ref().is_some_and(|(_, guard)| *guard) {
        return Ok(true);
    }
    let stored: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT options_json,answer_text FROM pending_questions WHERE task_id=? AND id=?",
            (task, question),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((options, answer)) = stored else {
        return Ok(true);
    };
    if let Some(index) = selected.and_then(|i| usize::try_from(i).ok()) {
        let ids: Vec<String> = asked
            .and_then(|(ids, _)| ids)
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        return Ok(ids.get(index).is_some_and(|id| id.starts_with("retry")));
    }
    let options: Vec<Value> = options
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let answer = answer.unwrap_or_default();
    let answer = answer.trim();
    let offered = options.iter().any(|option| {
        super::waits::option_label(option)
            .is_some_and(|label| label.trim().eq_ignore_ascii_case(answer))
    });
    Ok(!offered)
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
    let set_tail: Vec<&Failure> = failures.iter().rev().take(MAX_SET_CYCLES).collect();
    let mut signatures = Vec::new();
    for f in &set_tail {
        let signature = (&f.commands, &f.scenarios);
        if !signatures.contains(&signature) {
            signatures.push(signature);
        }
    }
    let repeating_set = failures.len() >= MAX_SET_CYCLES
        && set_tail.iter().all(|f| !f.commands.is_empty())
        && (2..=MAX_SET_SIGNATURES).contains(&signatures.len())
        && signatures.iter().all(|signature| {
            set_tail
                .iter()
                .filter(|f| (&f.commands, &f.scenarios) == *signature)
                .count()
                >= 2
        });
    let (rule, matched): (&str, Vec<&Failure>) = if !same_state.is_empty() {
        let mut matched = same_state;
        matched.push(now);
        ("same_state", matched)
    } else if failures.len() >= MAX_CYCLES && tail.len() == MAX_CYCLES {
        ("cycle_cap", tail.into_iter().rev().collect())
    } else if repeating_set {
        ("set_cycle", set_tail.into_iter().rev().collect())
    } else {
        return Ok(None);
    };
    let digests: BTreeSet<&str> = matched.iter().filter_map(|f| f.digest.as_deref()).collect();
    let commands: BTreeSet<String> = now
        .commands
        .iter()
        .map(|check| match check {
            Check::Command(argv) => argv.join(" "),
            Check::Named(name) => name.clone(),
        })
        .collect();
    Ok(Some(json!({
        "rule":rule,
        "failure_event":current,
        "failures":matched.iter().map(|f| f.id).collect::<Vec<_>>(),
        "cycles":failures.len(),
        "signatures":signatures.len(),
        "commands":commands,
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

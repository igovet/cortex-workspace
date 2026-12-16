//! One interpretation of task effects. The receipt kernel decides what the
//! runtime observed. Scope and purpose decide what that evidence authorizes.
use super::{
    event_tx,
    transition::worker_retry::{ActionDecision, ActionReceipt},
};
use crate::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    /// Is execution fenced, irrespective of an unknown exit?
    Boot,
    /// Is there current uncertainty to deliver for reconciliation?
    Recovery,
    /// No unknown command result can authorize replay, even after review.
    Replay,
    /// The caller independently validates this review and the verifier.
    Completion { before: i64 },
    /// A process witness is required for every command.
    CommandSettlement,
    /// Keep all unresolved receipts, including retired revisions.
    Audit,
    /// A stall handoff requires fenced effects and known command outcomes.
    Delivery,
    /// Early dispatch after an accepted plan retains strictly bound historical commands.
    AcceptedPlanHandoff { before: i64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Clear,
    Historical { count: usize },
    Blocked,
}

#[derive(Clone, Copy)]
enum Scope<'a> {
    Task,
    Channel(&'a str),
    Claim {
        assignment: &'a str,
        attempt: Option<&'a str>,
    },
    Attempt {
        assignment: &'a str,
        attempt: &'a str,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Capture {
    None,
    FirstPage,
    Settle,
    WorkerRestart,
    History,
}

#[derive(Clone, Copy, PartialEq)]
enum Execution {
    Pending,
    Settled,
    ClosedByOwner,
}

struct Assessment {
    execution: Execution,
    outcome: ActionDecision,
    command: bool,
}

fn is_command(operation: &str) -> bool {
    matches!(operation, "command_run" | "outside_command")
}

impl Assessment {
    fn read(operation: &str, raw: &str) -> Self {
        let command = is_command(operation);
        let Ok(receipt) = serde_json::from_str::<ActionReceipt>(raw) else {
            return Self {
                execution: Execution::Pending,
                outcome: ActionDecision::BlockUnknown,
                command,
            };
        };
        let outcome = receipt.clone().decide("runtime_restart", operation);
        let execution = if receipt.closed_as_is() {
            Execution::ClosedByOwner
        } else if (command && receipt.process_settled(operation))
            || (!command && outcome != ActionDecision::BlockUnknown)
        {
            Execution::Settled
        } else {
            Execution::Pending
        };
        Self {
            execution,
            outcome,
            command,
        }
    }

    fn blocks(&self, purpose: Purpose) -> bool {
        match purpose {
            Purpose::Boot => self.execution == Execution::Pending,
            Purpose::CommandSettlement => self.command && self.execution != Execution::Settled,
            Purpose::Replay => self.outcome != ActionDecision::Known,
            Purpose::Delivery | Purpose::AcceptedPlanHandoff { .. } => {
                self.execution == Execution::Pending
                    || self.command && self.outcome != ActionDecision::Known
            }
            Purpose::Recovery | Purpose::Completion { .. } | Purpose::Audit => {
                self.outcome == ActionDecision::BlockUnknown
            }
        }
    }
}

struct Scan {
    verdict: Verdict,
    items: Vec<Value>,
}

const PAGE: usize = 32;

/// The SQL scope is part of the authority. Never scan unrelated workers to
/// decide a single attempt. Legacy unbound channels need the exact provision.
fn scan(
    db: &Connection,
    task: &str,
    scope: Scope<'_>,
    purpose: Purpose,
    capture: Capture,
) -> CoreResult<Scan> {
    let (from, assignment, attempt) = match scope {
        Scope::Task => ("runtime_requests r WHERE ?2 IS NULL AND ?3 IS NULL", None, None),
        Scope::Channel(actor) => ("runtime_requests r WHERE r.actor=?2 AND ?3 IS NULL", Some(actor), None),
        Scope::Claim { assignment, attempt } => ("trusted_channels c CROSS JOIN runtime_requests r
             ON c.channel_id=r.actor AND c.task_id=r.task_id
             WHERE c.task_id=?1 AND (c.assignment_id=?2 OR c.attempt_id=?3)", Some(assignment), attempt),
        Scope::Attempt { assignment, attempt } => ("trusted_channels c CROSS JOIN runtime_requests r
             ON c.channel_id=r.actor AND c.task_id=r.task_id
             WHERE c.task_id=?1 AND c.attempt_id=?3 AND (c.assignment_id=?2
               OR (c.assignment_id IS NULL AND c.channel_id=(SELECT channel_id FROM delegation_provisioning
                 WHERE task_id=?1 AND attempt_id=?3 AND idempotency_key=?2)))", Some(assignment), Some(attempt)),
    };
    let operations = match scope {
        Scope::Channel(_) => "(r.operation IN ('outside_command','command_run')
            OR (r.operation='project_git' AND json_type(r.result_json,'$.checkout')='object'))",
        _ if purpose == Purpose::CommandSettlement => "r.operation IN ('outside_command','command_run')",
        _ => "r.operation IN ('outside_command','outside_write','command_run','project_write','project_edit',
          'project_mkdir','project_delete','project_skill_link','draft_write','external_call')",
    };
    // Order only row identities, then stream the payloads once in receipt
    // order. Never sort JSON bodies or rerun the selection per output page.
    let mut statement = db.prepare(&format!(
        "SELECT request_key,operation,result_json,actor FROM runtime_requests
         WHERE rowid IN (SELECT r.rowid FROM {from} AND r.task_id=?1 AND {operations})
         ORDER BY rowid"
    ))?;
    let mut result = Scan {
        verdict: Verdict::Clear,
        items: Vec::new(),
    };
    let mut historical = 0;
    let mut rows = statement.query((task, assignment, attempt))?;
    while let Some(row) = rows.next()? {
        let operation: String = row.get(1)?;
        let raw = row.get_ref(2)?.as_str().unwrap_or("");
        let facts = Assessment::read(&operation, raw);
        if capture == Capture::Settle && facts.blocks(Purpose::CommandSettlement) {
            return Err(CoreError::Refused("native_command_outcome_pending"));
        }
        if !facts.blocks(purpose) {
            continue;
        }
        let item = || -> CoreResult<Value> {
            Ok(ActionReceipt::effect(
                row.get(3)?,
                row.get(0)?,
                operation.clone(),
                raw,
            )?)
        };
        if capture == Capture::WorkerRestart && facts.outcome == ActionDecision::Reverify {
            result.items.push(item()?);
            continue;
        }
        let before = match purpose {
            Purpose::Recovery => Some(i64::MAX),
            Purpose::Completion { before } | Purpose::AcceptedPlanHandoff { before } => {
                Some(before)
            }
            _ => None,
        };
        let mut effect = None;
        if let Some(before) =
            before.filter(|_| facts.command && facts.execution == Execution::Settled)
        {
            let identity = item()?;
            if historical_command_before(db, task, &identity, before)? {
                historical += 1;
                if capture == Capture::History {
                    result.items.push(identity);
                }
                continue;
            }
            effect = Some(identity);
        }
        result.verdict = Verdict::Blocked;
        if !matches!(capture, Capture::FirstPage | Capture::Settle) {
            return Ok(result);
        }
        result.items.push(match effect {
            Some(item) => item,
            None => item()?,
        });
        if capture == Capture::FirstPage && result.items.len() == PAGE {
            return Ok(result);
        }
    }
    if historical > 0 && result.verdict == Verdict::Clear {
        result.verdict = Verdict::Historical { count: historical };
    }
    Ok(result)
}

pub fn assess(db: &Connection, task: &str, purpose: Purpose) -> CoreResult<Verdict> {
    Ok(scan(db, task, Scope::Task, purpose, Capture::None)?.verdict)
}

/// Assess the same recovery evidence from rows at one committed file head.
pub(crate) fn file_recovery_blocked(
    stored: &crate::projections::FileCardFacts,
    task: &str,
) -> CoreResult<bool> {
    for row in stored.rows("runtime_requests", task) {
        let operation = row["operation"].as_str().unwrap_or("");
        if !matches!(
            operation,
            "outside_command"
                | "outside_write"
                | "command_run"
                | "project_write"
                | "project_edit"
                | "project_mkdir"
                | "project_delete"
                | "project_skill_link"
                | "draft_write"
                | "external_call"
        ) {
            continue;
        }
        let raw = row["result_json"].as_str().unwrap_or("");
        let facts = Assessment::read(operation, raw);
        if !facts.blocks(Purpose::Recovery) {
            continue;
        }
        if facts.command && facts.execution == Execution::Settled {
            let actor = row["actor"]
                .as_str()
                .ok_or(CoreError::Refused("unsupported_storage"))?;
            let key = row["request_key"]
                .as_str()
                .ok_or(CoreError::Refused("unsupported_storage"))?;
            let identity = ActionReceipt::effect(actor.into(), key.into(), operation.into(), raw)?;
            if file_historical_command(stored, task, &identity, raw) {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn file_historical_command(
    stored: &crate::projections::FileCardFacts,
    task: &str,
    effect: &Value,
    raw: &str,
) -> bool {
    let Some((actor, key, operation, call)) = command_identity(effect) else {
        return false;
    };
    let Ok(receipt) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    if receipt["tool_call_ref"] != call
        || receipt["settled"] != true
        || receipt["complete"] != false
        || !receipt["exit_code"].is_null()
        || !receipt["signal"].is_null()
        || !serde_json::from_str::<ActionReceipt>(raw)
            .is_ok_and(|receipt| receipt.process_settled(operation))
    {
        return false;
    }
    let Some(channel) = stored.rows("trusted_channels", task).find(|row| {
        row["channel_id"] == actor
            && row["role"] == "worker"
            && !row["revoked_at"].is_null()
            && row["assignment_id"].is_string()
            && row["attempt_id"].is_string()
    }) else {
        return false;
    };
    if !stored.rows("delegation_provisioning", task).any(|row| {
        row["channel_id"] == channel["channel_id"]
            && row["attempt_id"] == channel["attempt_id"]
            && row["idempotency_key"] == channel["assignment_id"]
            && row["owner_epoch"] == channel["owner_epoch"]
            && row["status"] == "terminated"
    }) || !stored.rows("capacity_reservations", task).any(|row| {
        row["assignment_ref"] == channel["assignment_id"]
            && row["attempt_id"] == channel["attempt_id"]
            && row["kind"] == "worker"
            && row["state"] == "released"
    }) {
        return false;
    }
    let rev = stored
        .rows("runtime_tasks", task)
        .next()
        .and_then(|row| row["revision"].as_i64())
        .unwrap_or_default();
    let events = stored
        .rows("runtime_events", task)
        .filter(|row| row["actor"] == "runtime");
    let payload = |row: &Value| {
        row["payload_json"]
            .as_str()
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .unwrap_or_default()
    };
    let accepted = events
        .clone()
        .rev()
        .find(|row| row["type"] == "PLAN_ACCEPTED" && payload(row)["revision"] == rev)
        .and_then(|row| row["id"].as_i64())
        .unwrap_or_default();
    let mut created = events.clone().filter(|row| {
        row["type"] == "ASSIGNMENT_CREATED"
            && payload(row)["assignment_ref"] == channel["assignment_id"]
    });
    let Some(prior) = created.next() else {
        return false;
    };
    created.next().is_none()
        && payload(prior)["revision"]
            .as_i64()
            .is_some_and(|prior| (1..rev).contains(&prior))
        && prior["id"].as_i64().is_some_and(|id| id < accepted)
        && events.clone().any(|row| {
            row["type"] == "RUNTIME_UNCERTAINTY_RECORDED"
                && payload(row)["effects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|effect| {
                        effect["actor"] == actor
                            && effect["request"] == key
                            && effect["operation"] == operation
                            && effect["tool_call_ref"] == call
                    })
        })
}

pub(super) fn channel_commands_known(db: &Connection, task: &str, actor: &str) -> CoreResult<bool> {
    Ok(scan(
        db,
        task,
        Scope::Channel(actor),
        Purpose::Replay,
        Capture::None,
    )?
    .verdict
        == Verdict::Clear)
}

pub(crate) fn claim_blocked(
    db: &Connection,
    task: &str,
    assignment: &str,
    attempt: Option<&str>,
) -> CoreResult<bool> {
    Ok(scan(
        db,
        task,
        Scope::Claim {
            assignment,
            attempt,
        },
        Purpose::Replay,
        Capture::None,
    )?
    .verdict
        == Verdict::Blocked)
}

pub(crate) fn retry_evidence(
    db: &Connection,
    task: &str,
    assignment: &str,
    attempt: &str,
    class: &str,
) -> CoreResult<Vec<Value>> {
    let capture = if class == "runtime_restart" {
        Capture::WorkerRestart
    } else {
        Capture::None
    };
    let read = scan(
        db,
        task,
        Scope::Attempt {
            assignment,
            attempt,
        },
        Purpose::Replay,
        capture,
    )?;
    if read.verdict == Verdict::Blocked {
        return Err(CoreError::Refused("lost_worker_action_outcome_unknown"));
    }
    Ok(read.items)
}

pub(crate) fn matches_history(
    db: &Connection,
    task: &str,
    before: i64,
    expected: &[Value],
) -> CoreResult<bool> {
    let read = scan(
        db,
        task,
        Scope::Task,
        Purpose::Completion { before },
        Capture::History,
    )?;
    Ok(read.verdict
        == (Verdict::Historical {
            count: expected.len(),
        })
        && read.items.iter().all(|effect| expected.contains(effect)))
}

/// First unresolved audit page. Recovery admissions use only current evidence.
pub fn unknown_effects(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(scan(db, task, Scope::Task, Purpose::Audit, Capture::FirstPage)?.items)
}

pub(super) fn current_effects(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(scan(db, task, Scope::Task, Purpose::Recovery, Capture::FirstPage)?.items)
}

pub(crate) fn require_commands_settled(db: &Connection, task: &str) -> CoreResult<()> {
    require(db, task, Purpose::CommandSettlement)
}

pub fn has_unsettled_execution_effects(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(assess(db, task, Purpose::Boot)? == Verdict::Blocked)
}

/// The same Boot assessment for a task's committed, file-backed receipts.
pub fn has_unsettled_execution_receipts<'a>(receipts: impl Iterator<Item = &'a Value>) -> bool {
    receipts
        .filter_map(|row| row["operation"].as_str().map(|operation| (row, operation)))
        .filter(|(_, operation)| {
            matches!(
                *operation,
                "outside_command"
                    | "outside_write"
                    | "command_run"
                    | "project_write"
                    | "project_edit"
                    | "project_mkdir"
                    | "project_delete"
                    | "project_skill_link"
                    | "draft_write"
                    | "external_call"
            )
        })
        .any(|(row, operation)| {
            Assessment::read(operation, row["result_json"].as_str().unwrap_or(""))
                .blocks(Purpose::Boot)
        })
}

pub(super) fn require(db: &Connection, task: &str, purpose: Purpose) -> CoreResult<()> {
    if assess(db, task, purpose)? == Verdict::Blocked {
        return Err(CoreError::Refused(
            if purpose == Purpose::CommandSettlement {
                "native_command_outcome_pending"
            } else {
                "native_outside_outcome_unknown"
            },
        ));
    }
    Ok(())
}

/// Scope recovery to its current work. A retired worker's command can remain
/// unknown indefinitely. Its first settlement still records the uncertainty;
/// later recoveries must not present it as a new interrupted command. This is
/// never evidence of success, authorization to repeat it or verification.
pub(super) fn retired_or_resolved(db: &Connection, task: &str, effect: &Value) -> CoreResult<bool> {
    let Some((actor, key, operation, call)) = command_identity(effect) else {
        return Ok(false);
    };
    // Missing or changed evidence cannot erase a previous uncertainty. The
    // primary key binds one request on one channel, including current work.
    let resolved = db
        .query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=?1 AND actor=?2
         AND request_key=?3 AND operation=?4",
            (task, actor, key, operation),
            |r| {
                Ok(r.get_ref(0)?
                    .as_str()
                    .ok()
                    .and_then(|raw| serde_json::from_str::<ActionReceipt>(raw).ok())
                    .is_some_and(|receipt| receipt.confirmed_exit(operation, call)))
            },
        )
        .optional()?;
    Ok(resolved == Some(true) || historical_command_before(db, task, effect, i64::MAX)?)
}

fn command_identity(effect: &Value) -> Option<(&str, &str, &str, &str)> {
    let field = |key: &str| effect[key].as_str().filter(|s| !s.trim().is_empty());
    let operation = field("operation")?;
    is_command(operation).then_some((
        field("actor")?,
        field("request")?,
        operation,
        field("tool_call_ref")?,
    ))
}

fn historical_command_before(
    db: &Connection,
    task: &str,
    effect: &Value,
    before: i64,
) -> CoreResult<bool> {
    let Some((actor, key, operation, call)) = command_identity(effect) else {
        return Ok(false);
    };
    let settled = db.query_row(
        "SELECT r.result_json FROM runtime_requests r
          JOIN runtime_tasks t ON t.task_id=r.task_id
          JOIN trusted_channels c ON c.channel_id=r.actor AND c.task_id=t.task_id
          JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
            AND p.attempt_id=c.attempt_id AND p.idempotency_key=c.assignment_id AND p.owner_epoch=c.owner_epoch
          JOIN capacity_reservations s ON s.task_id=c.task_id AND s.attempt_id=c.attempt_id
            AND s.assignment_ref=c.assignment_id AND s.kind='worker' AND s.state='released'
          WHERE r.task_id=?1 AND r.actor=?2 AND r.request_key=?3 AND r.operation=?4
            AND json_extract(r.result_json,'$.tool_call_ref')=?5
            AND json_type(r.result_json,'$.settled')='true'
            AND json_type(r.result_json,'$.complete')='false'
            AND json_extract(r.result_json,'$.exit_code') IS NULL
            AND json_extract(r.result_json,'$.signal') IS NULL
            AND c.role='worker' AND c.revoked_at IS NOT NULL AND p.status='terminated'
            AND (SELECT count(*)=1 AND min(json_extract(a.payload_json,'$.revision')) BETWEEN 1 AND t.revision-1
              AND max(a.id)<(SELECT max(id) FROM runtime_events WHERE task_id=t.task_id AND id<?6
                AND type='PLAN_ACCEPTED' AND actor='runtime'
                AND json_extract(payload_json,'$.revision')=t.revision)
              FROM runtime_events a WHERE a.task_id=t.task_id
              AND a.type='ASSIGNMENT_CREATED' AND a.actor='runtime'
              AND json_extract(a.payload_json,'$.assignment_ref')=c.assignment_id)
            AND EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.effects') f
              WHERE e.task_id=t.task_id AND e.type='RUNTIME_UNCERTAINTY_RECORDED' AND e.actor='runtime' AND e.id<?6
                AND json_extract(f.value,'$.actor')=?2 AND json_extract(f.value,'$.request')=?3
                AND json_extract(f.value,'$.operation')=?4 AND json_extract(f.value,'$.tool_call_ref')=?5)",
        (task, actor, key, operation, call, before),
        |r| Ok(r.get_ref(0)?.as_str().ok()
            .and_then(|raw| serde_json::from_str::<ActionReceipt>(raw).ok())
            .is_some_and(|receipt| receipt.process_settled(operation))),
    ).optional()?;
    Ok(settled == Some(true))
}

pub(super) fn retain_current(
    db: &Connection,
    task: &str,
    effects: &mut Vec<Value>,
) -> CoreResult<()> {
    let mut current = Vec::new();
    for item in effects.drain(..) {
        if !retired_or_resolved(db, task, &item)? {
            current.push(item);
        }
    }
    *effects = current;
    Ok(())
}

/// Before new work runs, the runtime settles what it can about effects with an
/// unknown outcome instead of holding the task for the owner. A write, edit, call or
/// other synchronous effect of a session that is now confirmed gone cannot still be
/// running: its receipt is settled with outcome `unknown`
/// (`settled_by: runtime_reverify`) and listed for the coordinator, which re-verifies
/// it from the files, Git state and receipts before redoing anything. A command whose
/// receipt is still unsettled may still run: the caller waits for the host to settle
/// it with process evidence (`native_command_outcome_pending`), never the owner.
/// Returns current uncertainty. Previously recorded commands of retired
/// revisions remain in the audit history and in the original receipts.
pub fn settle_unknown_effects_tx(db: &Transaction<'_>, task: &str) -> CoreResult<Vec<Value>> {
    // Finish the read before changing any receipt. Even an unsettled command
    // on the last page must prevent all earlier synchronous settlements.
    let unknown = scan(db, task, Scope::Task, Purpose::Recovery, Capture::Settle)?.items;
    for page in unknown.chunks(PAGE) {
        for effect in page {
            if matches!(
                effect["operation"].as_str(),
                Some("command_run" | "outside_command")
            ) {
                continue;
            }
            let changed = db.execute(
                "UPDATE runtime_requests SET result_json=json_set(
                    CASE WHEN json_type(result_json)='object' THEN result_json ELSE '{}' END,
                    '$.settled',json('true'),'$.outcome','unknown',
                    '$.settled_by','runtime_reverify','$.settledAt',?)
                 WHERE task_id=? AND actor=? AND request_key=? AND operation=?
                   AND operation NOT IN ('command_run','outside_command')",
                (
                    crate::now(),
                    task,
                    effect["actor"].as_str(),
                    effect["request"].as_str(),
                    effect["operation"].as_str(),
                ),
            )?;
            if changed != 1 {
                return Err(CoreError::Refused("native_outside_outcome_unknown"));
            }
        }
        event_tx(
            db,
            task,
            "RUNTIME_UNCERTAINTY_RECORDED",
            json!({"effects":page,"settled_by":"runtime_reverify",
                "instruction":"These effects may or may not have taken place. Re-verify each one from the files, Git state and receipts before redoing it; never replay it blindly."}),
        )?;
    }
    Ok(unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_uncertainty_requires_the_same_command_and_an_observed_exit() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../store/schema.sql"))
            .unwrap();
        let effect = json!({"actor":"channel","request":"k","operation":"outside_command","tool_call_ref":"c"});
        let exit = json!({"tool_call_ref":"c","settled":true,"complete":true,"exit_code":1});
        let known = json!({"tool_call_ref":"c","complete":true,
            "reply":{"isError":false,"structuredContent":exit}});
        let mut unresolved = vec![effect.clone()];
        retain_current(&db, "t", &mut unresolved).unwrap();
        assert_eq!(unresolved, [effect.clone()]);
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t','k','channel','outside_command','-',?)",
            [known.to_string()],
        )
        .unwrap();
        let mut changed = Vec::new();
        for field in ["actor", "request", "tool_call_ref", "operation"] {
            let mut other = effect.clone();
            other[field] = json!(if field == "operation" {
                "command_run"
            } else {
                "other"
            });
            changed.push(other);
        }
        let mut prior = changed.clone();
        prior.push(effect.clone());
        retain_current(&db, "t", &mut prior).unwrap();
        assert_eq!(prior, changed);
        assert!(!retired_or_resolved(&db, "other", &effect).unwrap());
        for (field, value) in [
            ("tool_call_ref", json!("other")),
            ("exit_code", Value::Null),
            ("settled", json!(false)),
            ("launched", json!(false)),
            ("outcome_unknown", json!(true)),
            ("signal", json!(9)),
        ] {
            let mut conflicting = known.clone();
            conflicting["reply"]["structuredContent"][field] = value;
            db.execute(
                "UPDATE runtime_requests SET result_json=?",
                [conflicting.to_string()],
            )
            .unwrap();
            assert!(!retired_or_resolved(&db, "t", &effect).unwrap(), "{field}");
        }
    }
}

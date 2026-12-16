//! The runtime-built checkpoint a replacement worker receives after its predecessor's
//! attempt ended without a result because of the infrastructure (an interrupt, a
//! pause, a service stop, a vanished process, an engine or transport fault).
//!
//! The checkpoint is derived only from what the runtime recorded: the predecessor's
//! settled command receipts, its count of file operations, the reports it read, the
//! recorded ending, and a summary of the changes in its isolated copy (observed
//! from the retained checkout at stop or replacement). The replacement keeps the
//! same copy; commands whose outcome is recorded are never to be run again.
use crate::{lifecycle::event_tx, scheduler::retry::infrastructure_class, CoreResult};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

const COMMAND_LIMIT: usize = 40;
const REPORT_LIMIT: usize = 20;
const ARGV_CAP: usize = 240;

pub const RECORDED: &str = "ASSIGNMENT_CHECKPOINT_RECORDED";

/// Record the observed changes in a worker's retained copy once per assignment and
/// reason. An unreadable copy is recorded as unavailable, never as "no changes".
pub fn record_changes_tx(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    path: &Path,
    reason: &str,
) -> CoreResult<()> {
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
          AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.reason')=?)",
        (task, RECORDED, assignment, reason),
        |r| r.get(0),
    )?;
    if recorded {
        return Ok(());
    }
    let changes = match crate::workspace::worktrees::change_summary(path) {
        Ok(summary) => json!({"available":true,"summary":summary}),
        Err(error) => json!({"available":false,"reason":error.code()}),
    };
    // The engine session the stopped attempt held, as its configuration recorded it:
    // what a replacement may continue with `session/load` (the host still requires the
    // engine's own `loadSession` advertisement and an unchanged route, checkout and
    // instructions before it does, [`crate::session_resume`]).
    let session: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.session') FROM runtime_events WHERE task_id=? AND type=?
             AND json_extract(payload_json,'$.assignment')=? ORDER BY id DESC LIMIT 1",
            (task, crate::session_resume::CONFIGURED, assignment),
            |r| r.get(0),
        )
        .ok()
        .flatten();
    event_tx(
        db,
        task,
        RECORDED,
        json!({"revision":revision,"node":node,"assignment_ref":assignment,"reason":reason,"changes":changes,
            "engine_session":session}),
    )?;
    Ok(())
}

fn clip(text: &str, cap: usize) -> String {
    let mut out: String = text.chars().take(cap).collect();
    if text.chars().count() > cap {
        out.push('…');
    }
    out
}

struct Attempt {
    commands: Vec<Value>,
    unsettled: Vec<Value>,
    edits: usize,
    reports: Vec<Value>,
}

fn attempt_facts(db: &Connection, task: &str, assignment: &str) -> CoreResult<Attempt> {
    let channels = db
        .prepare(
            "SELECT channel_id FROM trusted_channels WHERE task_id=? AND assignment_id=? AND role='worker'",
        )?
        .query_map((task, assignment), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Attempt {
        commands: Vec::new(),
        unsettled: Vec::new(),
        edits: 0,
        reports: Vec::new(),
    };
    for channel in &channels {
        let rows = db
            .prepare(
                "SELECT operation,result_json FROM runtime_requests WHERE task_id=? AND actor=?
                 AND operation IN ('command_run','outside_command','project_edit','project_write','project_delete','project_mkdir')
                 ORDER BY rowid",
            )?
            .query_map((task, channel), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (operation, raw) in rows {
            let receipt: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            if operation.starts_with("project_") {
                if receipt["complete"] == true {
                    out.edits += 1;
                }
                continue;
            }
            let argv = receipt["argv"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            if argv.is_empty() {
                continue;
            }
            let mut item = json!({"command":clip(&argv,ARGV_CAP)});
            if let Some(cwd) = receipt["cwd"].as_str() {
                item["cwd"] = json!(clip(cwd, ARGV_CAP));
            }
            let settled = receipt["complete"] == true
                && (!receipt["exit_code"].is_null() || !receipt["signal"].is_null());
            if settled {
                item["exit_code"] = receipt["exit_code"].clone();
                if !receipt["signal"].is_null() {
                    item["signal"] = receipt["signal"].clone();
                }
                if let Some(failure) = receipt["failure"].as_str() {
                    item["failure"] = json!(clip(failure, 120));
                }
                out.commands.push(item);
            } else {
                out.unsettled.push(item);
            }
        }
        let reads = db
            .prepare(
                "SELECT json_extract(payload_json,'$.report_id'),substr(json_extract(payload_json,'$.sha256'),1,12),
                        max(json_extract(payload_json,'$.end_character')),max(json_extract(payload_json,'$.total_characters'))
                 FROM runtime_events WHERE task_id=? AND type='REPORT_PAGE_READ' AND actor='runtime'
                   AND json_extract(payload_json,'$.channel_id')=? GROUP BY 1,2 ORDER BY min(id)",
            )?
            .query_map((task, channel), |r| {
                Ok(json!({"report_id":r.get::<_,Option<String>>(0)?,"sha256_prefix":r.get::<_,Option<String>>(1)?,
                    "read_through":r.get::<_,Option<i64>>(2)?,"total_characters":r.get::<_,Option<i64>>(3)?}))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        out.reports.extend(reads);
    }
    Ok(out)
}

/// The checkpoint for the node's current attempt, or `None` when its predecessor did
/// not end for an infrastructure reason or recorded nothing to carry.
pub fn continuation(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<Value>> {
    let retries = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND actor='runtime'
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=? ORDER BY id",
        )?
        .query_map((task, node, revision), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut lineage: Vec<Value> = Vec::new();
    for raw in retries {
        let retry: Value = serde_json::from_str(&raw)?;
        let class = retry["failure_class"].as_str().unwrap_or_default();
        if retry["previous_assignment"].is_string() && infrastructure_class(class) {
            lineage.push(retry);
        }
    }
    let Some(latest) = lineage.last() else {
        return Ok(None);
    };
    let mut commands: Vec<Value> = Vec::new();
    let mut unsettled: Vec<Value> = Vec::new();
    let mut reports: Vec<Value> = Vec::new();
    let mut edits = 0;
    for retry in &lineage {
        let previous = retry["previous_assignment"].as_str().unwrap_or_default();
        let facts = attempt_facts(db, task, previous)?;
        commands.extend(facts.commands);
        unsettled.extend(facts.unsettled);
        reports.extend(facts.reports);
        edits += facts.edits;
    }
    let mut seen = std::collections::BTreeSet::new();
    reports.retain(|r| seen.insert(r["report_id"].to_string() + &r["sha256_prefix"].to_string()));
    let omitted = commands.len().saturating_sub(COMMAND_LIMIT);
    let commands: Vec<Value> = commands.into_iter().skip(omitted).collect();
    let previous = latest["previous_assignment"].as_str().unwrap_or_default();
    let changes: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.changes') FROM runtime_events WHERE task_id=? AND type=?
             AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
            (task, RECORDED, previous),
            |r| r.get(0),
        )
        .ok();
    let ending = &latest["ending"];
    let mut checkpoint = json!({
        "resumes_assignment":previous,
        "interruption":{"class":latest["failure_class"],
            "cause":ending["cause"],"exit":ending["exit"],
            "owner_paused":ending["owner_paused"],"transport_close":ending["transport_close"]},
        "completed_commands":commands,
        "completed_commands_omitted":omitted,
        "file_operations_recorded":edits,
        "reports_already_read":reports.into_iter().take(REPORT_LIMIT).collect::<Vec<_>>(),
        "rules":"You are continuing the same assignment after an interruption. Your isolated copy still holds your earlier changes: inspect them instead of redoing them. Do not rerun a command listed under completed_commands only to learn its outcome; its recorded outcome stands as history. A check you cite as passed or failed in result_submit needs a receipt from this attempt: run that check once now and cite the fresh tool_call_ref (an earlier attempt's reference is recorded unverified with evidence_gap foreign_attempt). Reconcile every command under unsettled_commands against its original receipt and observed effects before proposing any repeat. Required reports are re-read for this attempt only to satisfy the result check."
    });
    if let Some(changes) = changes.and_then(|c| serde_json::from_str::<Value>(&c).ok()) {
        checkpoint["changes_in_your_copy"] = changes;
    }
    if !unsettled.is_empty() {
        checkpoint["unsettled_commands"] = json!(unsettled);
    }
    if !latest["reverify"].is_null() {
        checkpoint["reverify"] = latest["reverify"].clone();
    }
    let carries = !checkpoint["completed_commands"]
        .as_array()
        .is_none_or(Vec::is_empty)
        || edits > 0
        || checkpoint.get("changes_in_your_copy").is_some()
        || !checkpoint["reports_already_read"]
            .as_array()
            .is_none_or(Vec::is_empty)
        || checkpoint.get("unsettled_commands").is_some();
    Ok(carries.then_some(checkpoint))
}

/// At a service stop, after the live workers have ended: record what each running
/// worker changed in its retained copy so the replacement can continue from it.
/// Returns how many checkpoints were recorded; a copy that cannot be observed is
/// recorded as unavailable.
pub fn record_running_tx(db: &Connection, reason: &str) -> CoreResult<usize> {
    let mut recorded = 0;
    for (task, revision, node, assignment, path) in
        crate::workspace::worktrees::assignments::running_worker_checkouts(db)?
    {
        record_changes_tx(db, &task, revision, &node, &assignment, &path, reason)?;
        recorded += 1;
    }
    Ok(recorded)
}

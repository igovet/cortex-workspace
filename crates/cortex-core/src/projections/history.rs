//! Allowlisted display projection; never return read bodies, thoughts or raw envelopes.
mod backend;
mod file_display;
use backend::Backend;
use super::{field, row, ver};
use crate::{error::refuse, store::journal, CoreError, CoreResult};
use rusqlite::{types::Value as ValueSql, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{borrow::Cow, collections::HashMap};
use workspace_protocol::{
    core::{Page, Version},
    read::{HistoryRow, ReadPage, ResultSnapshot, WorkerDispatch, WorkerDispatchRoute},
};

fn hidden(title: &str) -> bool {
    let name = title
        .trim()
        .rsplit("__")
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    matches!(
        name.as_str(),
        "agent_thought_chunk"
            | "thought"
            | "thinking"
            | "reasoning"
            | "wait"
            | "wait_agent"
            | "task_notification"
            | "usage_update"
            | "current_mode_update"
            | "config_option_update"
            | "available_commands_update"
            | "session_info_update"
            | "turn_started"
            | "turn_complete"
    )
}
fn merge(old: &mut Value, new: &Value) {
    if let (Some(old), Some(new)) = (old.as_object_mut(), new.as_object()) {
        for (k, v) in new {
            if v.is_null() {
                continue;
            }
            if matches!(k.as_str(), "rawInput" | "raw_input" | "input") {
                if v.as_object().is_some_and(|m| m.is_empty()) || v.as_str() == Some("") {
                    continue;
                }
                if let Some(prior) = old.get_mut(k).filter(|o| o.is_object() && v.is_object()) {
                    merge(prior, v);
                    continue;
                }
            }
            old.insert(k.clone(), v.clone());
        }
    }
}
pub(super) fn shell_word(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}
fn output_text(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.into());
    }
    if let Some(a) = v.as_array() {
        let mut parts = a.iter().filter_map(output_text);
        let mut text = parts.next()?;
        for part in parts.filter(|s| !s.is_empty()) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&part);
        }
        return Some(text);
    }
    ["output", "text", "stdout", "formatted_output", "content"]
        .into_iter()
        .find_map(|k| v.get(k))
        .and_then(output_text)
}

/// Selected command text from a retained update. No text (including a terminal
/// reference or an empty content list) is distinct from captured text of length zero.
/// Callers must first check command identity and exclude private calls.
pub fn retained_command_text(update: &Value) -> Option<String> {
    let raw = ["rawOutput", "raw_output", "output"]
        .into_iter()
        .find_map(|key| update.get(key))
        .and_then(output_text);
    // Preserve the display's content fallback when there is no non-empty raw text.
    match raw {
        Some(text) if !text.is_empty() => Some(text),
        empty_or_missing => update
            .get("content")
            .and_then(output_text)
            .or(empty_or_missing),
    }
}
fn detail(update: &Value) -> Value {
    let mut raw = update
        .get("rawInput")
        .or_else(|| update.get("raw_input"))
        .or_else(|| update.get("input"))
        .cloned()
        .unwrap_or(json!({}));
    if let Some(s) = raw.as_str() {
        raw = serde_json::from_str(s).unwrap_or(json!({}));
    }
    if raw["server"] == "cortex" && raw["arguments"].is_object() {
        raw = raw["arguments"].clone();
    } else if raw["input"].is_object() {
        raw = raw["input"].clone();
    }
    let title = field(update, "title").unwrap_or("Tool activity");
    let kind = field(update, "tool_kind")
        .or_else(|| field(update, "kind"))
        .unwrap_or("other");
    let mut d = json!({"title":title,"callId":field(update,"toolCallId").or_else(||field(update,"activity_ref")).unwrap_or(""),"kind":kind});
    if let Some(s) = field(update, "status") {
        d["status"] = json!(s);
    }
    let mcp = &update["_meta"]["cortexMcpServerStatus"];
    if let (Some(server), Some(status @ ("failed" | "needs-auth"))) =
        (field(mcp, "server"), field(mcp, "status"))
    {
        if !server.is_empty()
            && server.len() <= 128
            && server
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            d["mcpServerStatus"] = json!({"server":server,"status":status});
        }
    }
    if let (Some(attempt), Some(reference)) = (
        field(&update["commandOutputRef"], "attemptId"),
        field(&update["commandOutputRef"], "toolCallRef"),
    ) {
        if matches!(
            title,
            "mcp__cortex__command_run" | "mcp__cortex__outside_command"
        ) && d["callId"] == format!("cortex-broker:{attempt}:{reference}")
        {
            d["commandOutputRef"] = json!({"attemptId":attempt,"toolCallRef":reference});
        }
    }
    for (target, keys) in [
        (
            "path",
            vec!["file_path", "filePath", "path", "absolutePath"],
        ),
        ("command", vec!["command", "cmd"]),
        ("query", vec!["query", "pattern", "q"]),
        (
            "ref",
            vec!["report_id", "report_ref", "draft_id", "source_ref", "skill"],
        ),
    ] {
        if let Some(s) = keys.iter().find_map(|k| field(&raw, k)) {
            d[target] = json!(s);
        }
    }
    if d.get("path").is_none() {
        if let Some(s) = field(&update["locations"][0], "path") {
            d["path"] = json!(s);
        }
    }
    for key in ["command", "argv"] {
        if d.get("command").is_none() {
            if let Some(a) = raw[key]
                .as_array()
                .filter(|a| a.iter().all(|v| v.is_string()))
            {
                d["command"] = json!(a
                    .iter()
                    .map(|v| shell_word(v.as_str().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(" "));
            }
        }
    }
    let operation = title
        .rsplit("__")
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    let private = matches!(
        operation.as_str(),
        "create_draft" | "draft_write" | "write_report" | "result_submit"
    );
    if private && kind == "edit" {
        d["kind"] = json!("other");
    }
    // A refused call's reason as display history retained it (bounded and
    // redacted there), never for a private report or draft call.
    if let Some(s) = field(update, "failure").filter(|s| !s.trim().is_empty()) {
        d["failure"] = json!(s.chars().take(1000).collect::<String>());
    }
    if operation == "read_batch" {
        if let Some(items) = update["batchResults"].as_array().filter(|a| a.len() <= 8) {
            let members: Vec<_> = items
                .iter()
                .filter_map(|item| {
                    let id = field(item, "id")?;
                    let tool = field(item, "tool")?;
                    let status = field(item, "status")?;
                    if id.len() > 128
                        || tool.len() > 128
                        || !matches!(
                            status,
                            "ok" | "paged" | "deferred" | "image_deferred" | "error" | "not_run"
                        )
                    {
                        return None;
                    }
                    Some(json!({"id":id,"tool":tool,"status":status}))
                })
                .collect();
            d["batchResults"] = json!(members);
        }
        if let Some(s) = field(update, "batchNotice").filter(|s| !s.trim().is_empty()) {
            d["batchNotice"] = json!(s.chars().take(300).collect::<String>());
        }
    }
    let edit = !private
        && (kind == "edit"
            || matches!(
                operation.as_str(),
                "project_edit"
                    | "project_write"
                    | "outside_write"
                    | "edit"
                    | "write"
                    | "multiedit"
                    | "apply_patch"
            ));
    if edit {
        for (target, keys) in [
            ("oldText", vec!["old_string", "oldString", "oldText"]),
            (
                "newText",
                vec!["new_string", "newString", "newText", "content"],
            ),
        ] {
            if let Some(s) = keys.iter().find_map(|k| field(&raw, k)) {
                d[target] = json!(s);
            }
        }
        if let Some(a) = raw["edits"].as_array() {
            d["oldText"] = json!(a
                .iter()
                .filter_map(|v| field(v, "old_string"))
                .collect::<Vec<_>>()
                .join("\n"));
            d["newText"] = json!(a
                .iter()
                .filter_map(|v| field(v, "new_string"))
                .collect::<Vec<_>>()
                .join("\n"));
        }
    }
    // Diff contents are selected only for non-private calls, never a report body.
    if !private {
        if let Some(a) = update["content"].as_array() {
            for b in a.iter().filter(|b| b["type"] == "diff") {
                for k in ["path", "oldText", "newText"] {
                    if let Some(s) = field(b, k) {
                        d[k] = json!(s);
                    }
                }
            }
        }
    }
    // A file read or edit keeps its path link and diff; every other call carries its real
    // arguments and result, already bounded and credential-redacted when retained.
    let file_call = d.get("path").is_some()
        && (matches!(kind, "read" | "edit")
            || matches!(
                operation.as_str(),
                "project_read"
                    | "project_edit"
                    | "project_write"
                    | "project_delete"
                    | "project_mkdir"
                    | "outside_write"
                    | "project_skill_link"
            ));
    if !file_call {
        if raw.as_object().is_some_and(|m| !m.is_empty()) {
            d["input"] = json!(serde_json::to_string_pretty(&raw).unwrap_or_default());
        }
        if let Some(text) =
            retained_command_text(update).filter(|_| d.get("commandOutputRef").is_none())
        {
            d["output"] = json!(text);
        }
    }
    if update["projection_partial"] == true {
        d["notice"] = json!("Only the last 100 updates of this call are available in this view.");
    }
    if update["payload_offloaded"] == true {
        d["notice"] = json!("Only a clipped preview of this step was retained in this view.");
    }
    while serde_json::to_vec(&d).map_or(0, |b| b.len()) > 18000 {
        let key = d
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.len())))
            .max_by_key(|(_, n)| *n)
            .unwrap()
            .0;
        let s = d[&key].as_str().unwrap();
        d[&key] = json!(
            s.chars().take(s.chars().count() / 2).collect::<String>() + "\n[Content clipped]"
        );
    }
    d
}
/// Retained updates of one tool call that a display row merges: at most `PRIOR` of
/// them, newest first; past that bound, the call's first update is merged first.
const PRIOR: usize = 100;
/// The text a tool row starts with before its JSON.
pub const STEP_PREFIX: &str = "Workspace step: ";
/// The text of a compaction divider row (`kind` "system"); the Workspace draws it as a rule.
pub const COMPACTION_DIVIDER: &str = "Context compacted";
fn update_body<'a>(
    db: &Connection,
    session: &str,
    seq: i64,
    raw: &'a str,
) -> CoreResult<Cow<'a, str>> {
    if journal::is_reference("update", raw) {
        return Ok(Cow::Owned(journal::resolve(
            db,
            session,
            seq,
            "update",
            raw.to_owned(),
        )?));
    }
    Ok(Cow::Borrowed(raw))
}

fn display(
    db: &Connection,
    session: &str,
    seq: i64,
    raw: &str,
) -> CoreResult<Option<(String, String, Option<String>)>> {
    display_with(
        raw,
        |call| prior_updates(db, session, seq, call),
        |u| super::code_mode::calls(db, session, u),
    )
}
/// The retained updates of `call` up to `seq` that a display row merges (see `PRIOR`).
fn prior_updates(
    db: &Connection,
    session: &str,
    seq: i64,
    call: &str,
) -> CoreResult<(Vec<String>, Option<String>)> {
    let update_row = |r: &rusqlite::Row<'_>| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?));
    let hydrate = |(seq, raw)| journal::resolve(db, session, seq, "update", raw);
    let prior = db
        .prepare(&journal::call_updates_sql(db, false)?)?
        .query_map((session, seq, call), update_row)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(hydrate)
        .collect::<CoreResult<Vec<_>>>()?;
    let initial = if prior.len() >= PRIOR {
        db.query_row(
            &journal::call_updates_sql(db, true)?,
            (session, seq, call),
            update_row,
        )
        .optional()?
        .map(hydrate)
        .transpose()?
    } else {
        None
    };
    Ok((prior, initial))
}
/// `display` with the call's retained updates supplied by `prior` (given the call
/// identity): the newest `PRIOR` up to the row, newest first, and the call's first
/// update when that bound is reached.
fn display_with(
    raw: &str,
    prior: impl FnOnce(&str) -> CoreResult<(Vec<String>, Option<String>)>,
    script_calls: impl FnOnce(&Value) -> Vec<Value>,
) -> CoreResult<Option<(String, String, Option<String>)>> {
    let mut u: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return Ok(Some(("unknown".into(), String::new(), None))),
    };
    let kind = field(&u, "sessionUpdate").unwrap_or("");
    // The runtime's marker of a completed context compaction: a divider row.
    if kind == "compaction_update" {
        return Ok((field(&u, "status") == Some("completed"))
            .then(|| ("system".into(), COMPACTION_DIVIDER.into(), None)));
    }
    if !matches!(kind, "plan" | "tool_call" | "tool_call_update")
        || hidden(field(&u, "title").unwrap_or(""))
    {
        return Ok(None);
    }
    if let Some(call) = field(&u, "toolCallId").map(str::to_owned) {
        let (prior, initial) = prior(&call)?;
        let mut merged = json!({});
        if prior.len() >= PRIOR {
            if let Some(initial) = initial {
                merge(&mut merged, &serde_json::from_str::<Value>(&initial)?);
            }
        }
        for p in prior.iter().rev() {
            merge(&mut merged, &serde_json::from_str::<Value>(p)?);
        }
        if prior.len() >= 100 {
            merged["projection_partial"] = json!(true);
        }
        u = merged;
    }
    if hidden(field(&u, "title").unwrap_or("")) {
        return Ok(None);
    }
    let status = field(&u, "status").map(str::to_owned);
    if u["sessionUpdate"] == "plan" {
        let entries = u["entries"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|v| {
                        format!(
                            "{} · {}",
                            field(v, "content").unwrap_or(""),
                            field(v, "status").unwrap_or("unknown")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        return Ok(Some(("system".into(), format!("Plan\n{entries}"), None)));
    }
    let mut d = detail(&u);
    // OpenCode Code Mode: the step is a script wrapper; name the calls it made.
    if super::code_mode::is_script(&u) {
        d["script"] = json!(true);
        let calls = script_calls(&u);
        if !calls.is_empty() {
            d["calls"] = json!(calls);
        }
    }
    let title = field(&u, "title").unwrap_or("Tool activity");
    let text = if title.starts_with("Worker")
        || (!["path", "command", "query", "newText"]
            .iter()
            .any(|k| d.get(k).is_some())
            && u.get("toolCallId").is_none())
    {
        format!(
            "{title}{}",
            status
                .as_ref()
                .map(|s| format!(" · {s}"))
                .unwrap_or_default()
        )
    } else {
        if u["sessionUpdate"] == "tool_call_update" && u.get("title").is_none() {
            d.as_object_mut().unwrap().remove("title");
        }
        format!("{STEP_PREFIX}{}", serde_json::to_string(&d)?)
    };
    Ok(Some(("tool".into(), text, status)))
}
/// A tool step whose input, output and edit text together pass this many bytes is read compact.
const COMPACT_OVER: usize = 600;
/// The longest command text a compact step keeps (characters).
const COMPACT_COMMAND: usize = 400;
/// Input arguments a collapsed row reads its target from (`toolTarget`, `reportArgument` in the Workspace).
const TARGET_KEYS: [&str; 16] = [
    "file_path",
    "path",
    "query",
    "pattern",
    "report_id",
    "draft_id",
    "skill",
    "source_ref",
    "large_output_id",
    "tool_call_ref",
    "node_key",
    "task_id",
    "url",
    "kind",
    "name",
    "report_ref",
];
fn text_lines(t: &str) -> Vec<&str> {
    if t.is_empty() {
        return Vec::new();
    }
    let t = t
        .strip_suffix('\n')
        .map(|x| x.strip_suffix('\r').unwrap_or(x))
        .unwrap_or(t);
    t.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}
/// The lines an edit adds and removes, counted as the Workspace's `editDiff` does.
fn edit_counts(old: &str, new: &str) -> Option<(usize, usize)> {
    let (old, new) = (text_lines(old), text_lines(new));
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (removed, added) = (old.len() - head - tail, new.len() - head - tail);
    (removed + added > 0).then_some((added, removed))
}
/// A tool step's text as a collapsed row needs it: the call's name, target, status, failure and notices, a stub of its
/// input holding only the arguments a row reads its target from, the counts of an edit's changed lines, and the
/// marks `lazy` and `rowSeq` (the row's wire sequence). Its full input, output and edit text, and a long command, are
/// left out; `history.step` reads the row whole. A step with little to leave out is returned unchanged.
fn compact_step(text: String, wire_sequence: i64) -> String {
    let Some(body) = text.strip_prefix(STEP_PREFIX) else {
        return text;
    };
    let Ok(Value::Object(mut d)) = serde_json::from_str::<Value>(body) else {
        return text;
    };
    let len = |d: &serde_json::Map<String, Value>, k: &str| {
        d.get(k).and_then(Value::as_str).map_or(0, str::len)
    };
    let heavy: usize = ["input", "output", "oldText", "newText"]
        .iter()
        .map(|k| len(&d, k))
        .sum();
    let long_command = d
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.chars().count() > COMPACT_COMMAND);
    if heavy <= COMPACT_OVER && !long_command {
        return text;
    }
    let old = d.get("oldText").and_then(Value::as_str);
    let new = d.get("newText").and_then(Value::as_str);
    if old.is_some() || new.is_some() {
        if let Some((add, del)) = edit_counts(old.unwrap_or(""), new.unwrap_or("")) {
            d.insert("editAdd".into(), add.into());
            d.insert("editDel".into(), del.into());
        }
    }
    let stub = d
        .get("input")
        .and_then(Value::as_str)
        .and_then(|input| serde_json::from_str::<Value>(input).ok())
        .and_then(|input| {
            let args = input.as_object()?;
            let mut stub = serde_json::Map::new();
            for key in TARGET_KEYS {
                if let Some(v) = args
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                {
                    stub.insert(key.into(), Value::String(v.chars().take(300).collect()));
                }
            }
            for key in ["calls", "items"] {
                if let Some(a) = args.get(key).and_then(Value::as_array) {
                    stub.insert(key.into(), Value::Array(vec![json!({}); a.len().min(9)]));
                    break;
                }
            }
            (!stub.is_empty()).then(|| serde_json::to_string_pretty(&Value::Object(stub)).ok())?
        });
    for key in ["input", "output", "oldText", "newText"] {
        d.remove(key);
    }
    if let Some(stub) = stub {
        d.insert("input".into(), Value::String(stub));
    }
    if let Some(command) = d
        .get("command")
        .and_then(Value::as_str)
        .filter(|c| c.chars().count() > COMPACT_COMMAND)
    {
        let clipped: String = command.chars().take(COMPACT_COMMAND).collect();
        d.insert("command".into(), Value::String(clipped + "…"));
    }
    d.insert("lazy".into(), true.into());
    d.insert("rowSeq".into(), wire_sequence.into());
    format!("{STEP_PREFIX}{}", Value::Object(d))
}
/// One tool call of display history exactly as the task timeline presents it: the
/// call's retained updates up to `seq` merged into one selected "Workspace step"
/// (or its plain title), with its status. None for a hidden or non-tool update.
/// Other owner views (a worker's page) reuse it so both read the same rows the same way.
pub fn tool_step(
    db: &Connection,
    session: &str,
    seq: i64,
    raw: &str,
) -> CoreResult<Option<(String, Option<String>)>> {
    let raw = update_body(db, session, seq, raw)?;
    Ok(match display(db, session, seq, &raw)? {
        Some((kind, text, status)) if kind == "tool" => Some((text, status)),
        _ => None,
    })
}
/// `tool_step` for the row `seq` of a call whose retained updates were already read in
/// one pass: `updates` are every retained update of call `call` up to and including the
/// row, oldest first (`json_valid` rows whose text `toolCallId` is `call`). The same text
/// and status as `tool_step`, without one session scan per call. A row whose own call
/// identity reads differently is looked up exactly as `tool_step` does.
pub fn tool_step_from(
    db: &Connection,
    session: &str,
    seq: i64,
    raw: &str,
    call: &str,
    updates: &[String],
) -> CoreResult<Option<(String, Option<String>)>> {
    let read = display_with(
        raw,
        |parsed| {
            if parsed != call {
                return prior_updates(db, session, seq, parsed);
            }
            let prior = updates
                .iter()
                .rev()
                .take(PRIOR)
                .cloned()
                .collect::<Vec<_>>();
            let initial = (prior.len() >= PRIOR)
                .then(|| updates.first().cloned())
                .flatten();
            Ok((prior, initial))
        },
        |u| super::code_mode::calls(db, session, u),
    )?;
    Ok(match read {
        Some((kind, text, status)) if kind == "tool" => Some((text, status)),
        _ => None,
    })
}
/// The break a reader sees between two messages whose streamed rows follow each
/// other. Display history records a reply one chunk per row and the client joins
/// adjacent chunks back into one message, so without it the last sentence of one
/// message (say the coordinator's) ran straight into the next (a worker's).
const PARAGRAPH: &str = "\n\n";
/// A Workspace message may carry its exact runtime prompt identity after the attempt identity.
pub const WORKSPACE_REPLY_PREFIX: &str = "!workspace-turn:";
fn workspace_reply_turn(value: &str) -> Option<&str> {
    let turn = value
        .strip_prefix(WORKSPACE_REPLY_PREFIX)?
        .split_once(':')?
        .0;
    (turn.len() == 24 && turn.bytes().all(|b| b.is_ascii_hexdigit())).then_some(turn)
}
/// Whether this agent chunk begins a different message than the agent chunk
/// right before it: both carry an identity and the identities differ. A chunk
/// after a user message, or one with no recorded identity, is left as written.
fn starts_message(
    db: &Connection,
    session: &str,
    seq: i64,
    message: Option<&str>,
) -> CoreResult<bool> {
    let Some(message) = message else {
        return Ok(false);
    };
    let previous: Option<(String, Option<String>)> = db
        .prepare(
            "SELECT kind,message_id FROM host_transcript WHERE session_id=? AND seq<? ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(rusqlite::params![session, seq], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(matches!(previous, Some((kind, Some(id))) if kind == "agent_message" && id != message))
}
/// Whether an agent message was written by a worker or reviewer rather than the coordinator. A native message's identity is
/// `{attempt}:{engine message}`; only a message whose attempt the task recorded under a role other than the orchestrator
/// is attributed to a worker. Any other message (no identity, an older identity, the synthesis, an unknown attempt or a store
/// with no delegation record) stays the coordinator's, so an older history reads as it always did. `task` is the runtime task
/// the attempts are recorded under (`workspace_executions.runtime_task_id`), never the workspace task identity.
/// `known` remembers the answer per attempt for the read it belongs to (one SQLite snapshot): a conversation names a few
/// attempts and thousands of rows, and each row asked the store again.
fn from_worker(
    db: &Connection,
    task: &str,
    message: Option<&str>,
    known: &mut HashMap<String, bool>,
) -> CoreResult<bool> {
    let Some(attempt) = message
        .and_then(|m| m.split_once(':'))
        .map(|(a, _)| a)
        .filter(|a| !a.is_empty())
    else {
        return Ok(false);
    };
    let key = format!("worker:{attempt}");
    if let Some(answer) = known.get(&key) {
        return Ok(*answer);
    }
    let exists: bool = db.prepare("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='delegation_provisioning')")?.query_row([], |r| r.get(0))?;
    let answer = if exists {
        // Only two facts are needed.  Do not collect every retained role row
        // for an old attempt just to answer this boolean compatibility check.
        let (has_role, has_orchestrator): (bool, bool) = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND attempt_id=?2),
                    EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND attempt_id=?2 AND role_id='orchestrator')",
            (task, attempt),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        has_role && !has_orchestrator
    } else {
        false
    };
    known.insert(key, answer);
    Ok(answer)
}
/// One source row as `(seq, kind, text, update, recorded at, message identity)`.
type Source = (
    i64,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

// This query intentionally returns one scalar instead of the full set of
// published texts. It is used by the legacy compatibility path on retained
// history, where the event stream is not a bounded display page.
const PUBLISHED_EXISTS_SQL: &str = "SELECT EXISTS(SELECT 1 FROM runtime_events
    WHERE task_id=?1 AND type IN ('ANSWER_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','SYNTHESIS_SUBMITTED')
      AND json_type(payload_json,'$.text')='text'
      AND json_extract(payload_json,'$.text')=?2 LIMIT 1)";

/// Recover the result identity written by pre-snapshot runtimes. This is deliberately
/// task/row scoped: it never scans projects or loads transcript bodies, and only
/// accepts an exact synthesis publication in the completion cycle represented by
/// this assistant row. New snapshot rows bypass this path entirely.
fn legacy_result_snapshot(
    db: &Connection,
    task: &str,
    text: Option<&str>,
    at: &str,
    known: &mut HashMap<String, bool>,
) -> CoreResult<Option<ResultSnapshot>> {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let plain_text = text.strip_prefix(PARAGRAPH).unwrap_or(text);
    // Do not materialize every publication in a task. Long-lived tasks can
    // retain thousands of runtime events; an exact, scalar existence lookup
    // preserves the old match semantics while keeping this compatibility path
    // bounded in both rows and memory. Cache each exact candidate for this page.
    let mut published = false;
    for candidate in [text, plain_text] {
        let key = format!("published:{candidate}");
        let matches = if let Some(matches) = known.get(&key) {
            *matches
        } else {
            let matches: bool = db.query_row(
                PUBLISHED_EXISTS_SQL,
                (task, candidate),
                |row| row.get(0),
            )?;
            known.insert(key, matches);
            matches
        };
        published |= matches;
    }
    if !published {
        return Ok(None);
    }
    // Work out the lifecycle interval first. A text match alone is not enough:
    // the same synthesis may be proposed again after reopen, or appear in an
    // ordinary assistant reply. Accept exactly one runtime publication in one
    // post-boundary/pre-completion interval visible to this transcript row.
    let candidates = db
        .prepare(
            "SELECT c.id, p.id
             FROM runtime_events c
             JOIN runtime_events p ON p.task_id=c.task_id
               AND (p.actor='runtime' OR p.actor IS NULL)
               AND p.type IN ('ANSWER_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','SYNTHESIS_SUBMITTED')
               AND json_type(p.payload_json,'$.text')='text'
               AND json_extract(p.payload_json,'$.text') IN (?2,?3)
               AND p.id<c.id AND p.created_at<=?4
               AND p.id>COALESCE((SELECT max(previous.id) FROM runtime_events previous
                   WHERE previous.task_id=c.task_id AND previous.id<c.id
                     AND (previous.type='TASK_REOPENED' OR
                       (previous.type='TASK_STATE_CHANGED'
                        AND json_extract(previous.payload_json,'$.state')='COMPLETED'
                       AND json_extract(previous.payload_json,'$.previous') IS NOT 'COMPLETED'))),0)
               AND p.id=(SELECT max(last.id) FROM runtime_events last
                 WHERE last.task_id=c.task_id AND (last.actor='runtime' OR last.actor IS NULL)
                   AND last.type IN ('ANSWER_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','SYNTHESIS_SUBMITTED')
                   AND last.id<c.id AND last.created_at<=?4
                   AND last.id>COALESCE((SELECT max(previous_last.id) FROM runtime_events previous_last
                     WHERE previous_last.task_id=c.task_id AND previous_last.id<c.id
                       AND (previous_last.type='TASK_REOPENED' OR
                         (previous_last.type='TASK_STATE_CHANGED'
                          AND json_extract(previous_last.payload_json,'$.state')='COMPLETED'
                          AND json_extract(previous_last.payload_json,'$.previous') IS NOT 'COMPLETED'))),0))
             WHERE c.task_id=?1 AND (c.actor='runtime' OR c.actor IS NULL) AND c.type='TASK_STATE_CHANGED'
               AND json_extract(c.payload_json,'$.state')='COMPLETED'
               AND json_extract(c.payload_json,'$.previous') IS NOT 'COMPLETED'
               AND c.created_at<=?4
               ORDER BY c.id, p.id LIMIT 2",
        )?
        .query_map((task, text, plain_text, at), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut cycles = candidates
        .chunk_by(|a, b| a.0 == b.0)
        .map(|cycle| (cycle[0].0, cycle.last().unwrap().1));
    let Some((completion_id, source)) = cycles.next() else {
        return Ok(None);
    };
    // A row can only belong to one completion generation. Repeated matching
    // text in another generation is deliberately ambiguous, even though the
    // latest source within this generation is safe to select.
    if cycles.next().is_some() {
        return Ok(None);
    }
    // A newer runtime may have emitted the explicit marker alongside the old
    // assistant text. In that case the marker owns the identity; do not expose
    // a second synthetic result for the same publication.
    let marked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM host_updates
         WHERE session_id IN (SELECT acp_session_id FROM workspace_executions WHERE runtime_task_id=?1)
           AND json_valid(update_json)
           AND json_extract(update_json,'$.sessionUpdate')='workspace_result_snapshot'
           AND json_extract(update_json,'$.resultSnapshot.sourceEventId')=?2)",
        (task, source.to_string()),
        |row| row.get(0),
    )?;
    if marked {
        return Ok(None);
    }
    let version: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events
         WHERE task_id=?1 AND type='TASK_STATE_CHANGED'
           AND json_extract(payload_json,'$.state')='COMPLETED'
           AND json_extract(payload_json,'$.previous') IS NOT 'COMPLETED'
           AND id<=?2",
        (task, completion_id),
        |row| row.get(0),
    )?;
    Ok(Some(ResultSnapshot {
        source_event_id: source.to_string(),
        version: ver(version)?,
    }))
}

fn legacy_history_available(db: &Connection, task: &str) -> CoreResult<bool> {
    // Prepare once per history page. Old minimal fixtures/stores may not have
    // this table or actor column; preparation failure disables the optional
    // compatibility path without spending a VM step per assistant row.
    let Ok(_) = db.prepare("SELECT actor FROM runtime_events LIMIT 0") else {
        return Ok(false);
    };
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='COMPLETED')", [task], |row| row.get(0))?)
}
/// Decode only the next row from the ordered merge. Both inputs seek from
/// the cursor, and SQLite keeps a single lookahead per input. In particular
/// a page that fills its byte budget need not materialize the rest of either
/// range, including legacy inline bodies.
fn source_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}
/// Older runtimes persisted a generated language notice as one plain transcript
/// chunk, discarding its diagnostic metadata. Hide only those exact agent rows,
/// without rewriting retained history or treating arbitrary quotes as notices.
pub fn is_legacy_language_notice(kind: &str, text: Option<&str>) -> bool {
    kind == "agent_message"
        && matches!(text,
            Some("\n[Часть сообщения скрыта: ответ был дан на другом языке.]\n"
                | "\n[Part of the message was withheld because it was written in a different language.]\n"))
}

struct LegacyQuestionNarration<'db> {
    last: Option<(String, bool)>,
    context_last: Option<(String, Option<i64>)>,
    context_supported: Option<bool>,
    has_questions: Option<bool>,
    chunks: Option<rusqlite::Statement<'db>>,
}

impl<'db> LegacyQuestionNarration<'db> {
    fn new(db: &'db Connection) -> CoreResult<Self> {
        // A retained store can be opened read-only before its additive indexes
        // are installed. Leave its transcript visible instead of scanning it.
        let (indexed, events_indexed): (bool, bool) = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='host_transcript_by_message' AND tbl_name='host_transcript' AND type='index'),
                    EXISTS(SELECT 1 FROM sqlite_schema WHERE name='runtime_events_type' AND type='index')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let files = db.table_exists(Some("main"), "history_roots")?;
        let chunks = (indexed || files)
            .then(|| {
                // This prefix is too long to be an acknowledgement and holds
                // a complete journal reference when the chunk was offloaded.
                db.prepare(
                    "SELECT seq,substr(text,1,257),created_at FROM host_transcript
                 WHERE session_id=? AND kind='agent_message' AND message_id=? LIMIT 129",
                )
            })
            .transpose()?;
        Ok(Self {
            last: None,
            context_last: None,
            context_supported: None,
            has_questions: if events_indexed { None } else { Some(false) },
            chunks,
        })
    }

    // Resolve only a whole, bounded message on the exact recorded coordinator channel. A question opening and
    // its next settled turn must bracket every chunk; ambiguous openings and messages cut by an answer stay unlinked.
    fn context(
        &mut self,
        db: &Connection,
        session: &str,
        runtime: &str,
        source: &Source,
    ) -> CoreResult<Option<Version>> {
        let (_, kind, _, _, _, message) = source;
        let Some((id, (attempt, _))) = message
            .as_deref()
            .filter(|_| kind == "agent_message")
            .and_then(|id| id.split_once(':').map(|parts| (id, parts)))
        else {
            return Ok(None);
        };
        if let Some((previous, sequence)) = &self.context_last {
            if previous == id {
                return sequence.map(ver).transpose();
            }
        }
        if self.chunks.is_none() {
            return Ok(None);
        }
        let has_questions = if let Some(value) = self.has_questions {
            value
        } else {
            let value = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events INDEXED BY runtime_events_type
                WHERE type='USER_QUESTION_REQUESTED' AND task_id=?)",
                [runtime],
                |r| r.get(0),
            )?;
            self.has_questions = Some(value);
            value
        };
        if !has_questions {
            return Ok(None);
        }
        let supported = if let Some(value) = self.context_supported {
            value
        } else {
            let value = db.query_row(
                "SELECT count(*)=2 FROM sqlite_schema WHERE type='index' AND name IN
                ('runtime_events_settled_channel_time','runtime_requests_by_operation')",
                [],
                |r| r.get(0),
            )?;
            self.context_supported = Some(value);
            value
        };
        if !supported {
            return Ok(None);
        }
        // The lookup uses the message index and reads only this exact message, regardless of chunk count. Min/max
        // timestamps conservatively bracket every chunk even when an adapter's timestamps are not monotonic.
        let bounds: (Option<i64>, Option<String>, Option<String>) = db.query_row(
            "SELECT min(seq), min(created_at), max(created_at) FROM host_transcript
             WHERE session_id=? AND kind='agent_message' AND message_id=?",
            (session, id),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let sequence = if let (Some(first_seq), Some(first_at), Some(last_at)) = bounds {
            let mut query = db.prepare("SELECT DISTINCT json_extract(q.payload_json,'$.workspace_conversation_anchor.sequence')
                FROM delegation_provisioning p JOIN runtime_events q ON q.task_id=p.task_id
                WHERE p.task_id=?1 AND p.attempt_id=?2 AND q.type='USER_QUESTION_REQUESTED'
                  AND (json_extract(q.payload_json,'$.channel_id')=p.channel_id OR EXISTS (
                       SELECT 1 FROM runtime_requests rr WHERE rr.task_id=p.task_id AND rr.actor=p.channel_id
                         AND rr.operation='user_question_request' AND json_valid(rr.result_json)
                         AND json_extract(rr.result_json,'$.question_id')=json_extract(q.payload_json,'$.question_id')))
                  AND json_extract(q.payload_json,'$.workspace_conversation_anchor.session')=?3
                  AND json_extract(q.payload_json,'$.workspace_conversation_anchor.sequence')<?4
                  AND q.created_at<=?5
                  AND (SELECT CASE WHEN json_extract(e.payload_json,'$.stop_reason')='end_turn' THEN e.created_at END
                       FROM runtime_events e INDEXED BY runtime_events_settled_channel_time WHERE e.task_id=p.task_id AND e.type='NATIVE_TURN_SETTLED'
                         AND json_extract(e.payload_json,'$.channel_id')=p.channel_id AND e.created_at>=q.created_at
                       ORDER BY e.created_at LIMIT 1)>?6
                  AND NOT EXISTS (SELECT 1 FROM pending_questions pq WHERE pq.task_id=q.task_id
                       AND pq.id=json_extract(q.payload_json,'$.question_id') AND pq.answered_at IS NOT NULL AND pq.answered_at<=?6)
                  AND NOT EXISTS (SELECT 1 FROM json_each(q.payload_json,'$.questions') member
                       JOIN pending_questions pq ON pq.id=json_extract(member.value,'$.question_id') AND pq.task_id=q.task_id
                       WHERE pq.answered_at IS NOT NULL AND pq.answered_at<=?6)
                  AND NOT EXISTS (SELECT 1 FROM runtime_events a WHERE a.task_id=p.task_id AND a.type='USER_ANSWER_RECEIVED'
                       AND a.id>q.id AND a.created_at<=?6)
                  AND NOT EXISTS (SELECT 1 FROM runtime_events later WHERE later.task_id=p.task_id
                       AND later.type='USER_QUESTION_REQUESTED' AND later.id>q.id AND later.created_at<=?6)
                LIMIT 2")?;
            let matches = query
                .query_map(
                    (runtime, attempt, session, first_seq, &first_at, &last_at),
                    |r| r.get::<_, i64>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                None
            }
        } else {
            None
        };
        self.context_last = Some((id.to_owned(), sequence));
        sequence.map(ver).transpose()
    }

    fn hidden(
        &mut self,
        db: &Connection,
        session: &str,
        runtime: &str,
        source: &Source,
    ) -> CoreResult<bool> {
        let Some(chunks) = &mut self.chunks else {
            return Ok(false);
        };
        let (_, kind, _, _, _, message) = source;
        let Some((id, (attempt, _))) = message
            .as_deref()
            .filter(|_| kind == "agent_message")
            .and_then(|id| id.split_once(':').map(|parts| (id, parts)))
        else {
            return Ok(false);
        };
        if let Some((previous, hidden)) = &self.last {
            if previous == id {
                return Ok(*hidden);
            }
        }
        let hidden = legacy_question_acknowledgement(db, chunks, session, runtime, id, attempt)?;
        self.last = Some((id.to_owned(), hidden));
        Ok(hidden)
    }
}

fn legacy_question_acknowledgement(
    db: &Connection,
    chunks: &mut rusqlite::Statement<'_>,
    session: &str,
    runtime: &str,
    id: &str,
    attempt: &str,
) -> CoreResult<bool> {
    let mut rows = chunks
        .query_map((session, id), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.len() == 129 {
        return Ok(false);
    }
    rows.sort_unstable_by_key(|row| row.0);
    let Some((first_seq, _, first_at)) = rows.first() else {
        return Ok(false);
    };
    let mut text = String::new();
    for (offset, (seq, piece, _)) in rows.iter().enumerate() {
        if *seq != first_seq + offset as i64 {
            return Ok(false);
        }
        if journal::is_reference("text", piece) {
            text.push_str(&journal::resolve(db, session, *seq, "text", piece.clone())?);
        } else {
            text.push_str(piece);
        }
        if !crate::question_narration::possible_acknowledgement(&text) {
            return Ok(false);
        }
    }
    if !crate::question_narration::is_acknowledgement(&text) {
        return Ok(false);
    }
    let last_at = &rows.last().unwrap().2;
    // Historical records have an exact channel and question anchor but no
    // per-message turn generation. Require the previous question and next
    // normal settlement to bracket the whole message on that same attempt.
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM delegation_provisioning p JOIN runtime_events q ON q.task_id=p.task_id
           WHERE p.task_id=?1 AND p.attempt_id=?2 AND q.type='USER_QUESTION_REQUESTED'
             AND json_extract(q.payload_json,'$.channel_id')=p.channel_id
             AND json_extract(q.payload_json,'$.workspace_conversation_anchor.session')=?3
             AND json_extract(q.payload_json,'$.workspace_conversation_anchor.sequence')<?4
             AND q.created_at<=?5
             AND (SELECT CASE WHEN json_extract(e.payload_json,'$.stop_reason')='end_turn'
                              THEN e.created_at END
                   FROM runtime_events e WHERE e.task_id=p.task_id
                   AND e.type='NATIVE_TURN_SETTLED'
                   AND json_extract(e.payload_json,'$.channel_id')=p.channel_id
                   AND e.created_at>=q.created_at ORDER BY e.created_at LIMIT 1)>?6
             AND NOT EXISTS (SELECT 1 FROM runtime_events a WHERE a.task_id=p.task_id
                   AND a.type='USER_ANSWER_RECEIVED' AND a.id>q.id AND a.created_at<=?6
                   AND json_extract(a.payload_json,'$.question_id')=json_extract(q.payload_json,'$.question_id'))
         )",
        (runtime, attempt, session, first_seq, first_at, last_at),
        |row| row.get::<_, bool>(0),
    )?)
}

/// The display row one source row reads as, or None for a row the conversation leaves out (a worker's narration or
/// tool call, a hidden update). Every row reads the same whichever direction it is read in: what it merges (its
/// call's earlier updates, the message before it) is looked up by its own position.
const DISPATCH_ROUTE_SQL: &str = "SELECT e.payload_json FROM trusted_channels c INDEXED BY trusted_channels_by_worker_attempt
        CROSS JOIN runtime_events e INDEXED BY runtime_events_configured_channel
        WHERE c.task_id=?1 AND c.attempt_id=?2 AND c.assignment_id=?3 AND c.role='worker'
          AND e.task_id=c.task_id AND e.type='NATIVE_SESSION_CONFIGURED' AND json_valid(e.payload_json) AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
        ORDER BY e.id DESC LIMIT 1";

fn dispatch_route(
    db: &Connection,
    task: &str,
    worker: &str,
    attempt: &str,
) -> CoreResult<Option<WorkerDispatchRoute>> {
    // Inspection opens may predate these additive indexes. Do not scan an old store or substitute a planned route.
    let indexed: bool = db.query_row(
        "SELECT count(*)=2 FROM sqlite_schema WHERE type='index' AND name IN
        ('trusted_channels_by_worker_attempt','runtime_events_configured_channel')",
        [],
        |r| r.get(0),
    )?;
    if !indexed {
        return Ok(None);
    }
    let raw: Option<String> = db
        .query_row(DISPATCH_ROUTE_SQL, (task, attempt, worker), |r| r.get(0))
        .optional()?;
    let Some(value) = raw.map(|s| serde_json::from_str::<Value>(&s)).transpose()? else {
        return Ok(None);
    };
    Ok(worker_route(&value))
}

fn worker_route(value: &Value) -> Option<WorkerDispatchRoute> {
    let engine = field(value, "engine").filter(|engine| !engine.is_empty())?;
    let model = field(value, "model").filter(|model| !model.is_empty())?;
    let effort = ["thought_level", "effort", "reasoning_effort"]
        .into_iter()
        .find_map(|key| field(&value["parameters"], key).filter(|value| !value.is_empty()))
        .unwrap_or("");
    Some(WorkerDispatchRoute {
        engine: engine.into(),
        model: model.into(),
        effort: effort.into(),
        model_label: field(value, "model_label")
            .filter(|label| !label.is_empty())
            .map(str::to_owned),
    })
}

const DISPATCH_OUTCOME_SQL: &str = "SELECT DISTINCT CASE
        WHEN type='WORKER_FAILED' AND json_extract(payload_json,'$.failure_class')='owner_paused'
          THEN 'OWNER_PAUSED_RETIREMENT'
        ELSE type END FROM runtime_events
    WHERE task_id=?1 AND type IN ('WORKER_FAILED','WORKER_COMPLETED') AND actor='runtime'
      AND json_valid(payload_json) AND json_extract(payload_json,'$.attempt_id')=?2
      AND json_extract(payload_json,'$.assignment_ref')=?3 LIMIT 2";

const DISPATCH_ENDING_SQL: &str = "SELECT DISTINCT
    json_extract(payload_json,'$.failure_class'), json_extract(payload_json,'$.cause'),
    json_extract(payload_json,'$.ending.last_refusal')
    FROM runtime_events
    WHERE task_id=?1 AND type='ATTEMPT_ENDED' AND actor='runtime'
      AND json_valid(payload_json) AND json_extract(payload_json,'$.attempt')=?2
      AND json_extract(payload_json,'$.assignment_ref')=?3 LIMIT 2";

fn dispatch_label(
    db: &Connection,
    task: &str,
    dispatch: &WorkerDispatch,
) -> CoreResult<Option<String>> {
    let identity = (task, &dispatch.attempt_id, &dispatch.worker_id);
    // The delivery index narrows this to the attempt before extracting its profile and module IDs.
    // Never hydrate the brief, the instructions or the report to display a worker name.
    let label: Option<(String, String)> = db.query_row(
        "SELECT json_extract(payload_json,'$.profile'),
                (SELECT json_group_array(json_extract(m.value,'$.id'))
                 FROM json_each(e.payload_json,'$.competency_modules') m WHERE m.type='object')
         FROM runtime_events e WHERE task_id=?1 AND type='NATIVE_ATTEMPT_DELIVERY' AND actor='runtime'
           AND json_valid(payload_json) AND json_extract(payload_json,'$.attempt')=?2
           AND json_extract(payload_json,'$.assignment_ref')=?3 AND json_extract(payload_json,'$.role')='worker'
           AND json_type(payload_json,'$.profile')='text' ORDER BY id LIMIT 1",
        identity, |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    if let Some((role, modules)) = label.filter(|(role, _)| !role.is_empty()) {
        let modules: Vec<Value> = serde_json::from_str(&modules)?;
        return Ok(Some(
            workspace_protocol::worker_labels::display_label(
                role.strip_prefix("worker-").unwrap_or(&role),
                modules.iter().filter_map(Value::as_str),
            )
            .into_owned(),
        ));
    }
    Ok(None)
}

fn dispatch_outcome(
    db: &Connection,
    task: &str,
    dispatch: &WorkerDispatch,
) -> CoreResult<Option<(&'static str, Option<&'static str>)>> {
    let outcomes = db
        .prepare(DISPATCH_OUTCOME_SQL)?
        .query_map((task, &dispatch.attempt_id, &dispatch.worker_id), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let endings = db
        .prepare(DISPATCH_ENDING_SQL)?
        .query_map((task, &dispatch.attempt_id, &dispatch.worker_id), |r| {
            Ok((
                r.get::<_, ValueSql>(0)?,
                r.get::<_, ValueSql>(1)?,
                r.get::<_, ValueSql>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let failed = |kind: &String| kind == "WORKER_FAILED";
    let completed = |kind: &String| kind == "WORKER_COMPLETED";
    Ok(match (outcomes.as_slice(), endings.as_slice()) {
        ([kind], [(class, cause, refusal)])
            if kind == "OWNER_PAUSED_RETIREMENT" && matches!(class, ValueSql::Text(class) if class == "owner_paused") =>
        {
            dispatch_ending(class, cause, refusal)
        }
        ([kind], []) if failed(kind) => Some(("failed", None)),
        ([kind], []) if completed(kind) => Some(("completed", None)),
        ([], [(class, cause, refusal)]) => dispatch_ending(class, cause, refusal),
        ([kind], [(class, cause, refusal)]) if failed(kind) => {
            dispatch_ending(class, cause, refusal).filter(|(status, _)| *status == "failed")
        }
        _ => None,
    })
}

fn dispatch_ending(
    class: &ValueSql,
    cause: &ValueSql,
    refusal: &ValueSql,
) -> Option<(&'static str, Option<&'static str>)> {
    fn as_text(value: &ValueSql) -> Option<&str> {
        match value {
            ValueSql::Text(text) => Some(text.as_str()),
            _ => None,
        }
    }
    ending_status(as_text(class), as_text(cause), as_text(refusal))
}

fn ending_status(
    class: Option<&str>,
    cause: Option<&str>,
    refusal: Option<&str>,
) -> Option<(&'static str, Option<&'static str>)> {
    let (class, cause) = (class?, cause?);
    match (class, cause, refusal) {
        ("owner_paused", "native_task_interrupted", _) => {
            Some(("interrupted", Some("native_task_interrupted")))
        }
        ("runtime_restart", "native_service_stopped", _) => {
            Some(("interrupted", Some("native_service_stopped")))
        }
        ("result_refused" | "worker_lost", _, Some("review_project_revision_unstable")) => {
            Some(("failed", Some("review_project_revision_unstable")))
        }
        ("owner_paused" | "runtime_restart", _, _) => Some(("interrupted", None)),
        _ if !class.is_empty() && !cause.is_empty() => Some(("failed", None)),
        _ => None,
    }
}

trait DisplayFacts {
    fn from_worker(&mut self, message: Option<&str>) -> CoreResult<bool>;
    fn resolve(&self, seq: i64, kind: &str, raw: String) -> CoreResult<String>;
    fn dispatch(&self, dispatch: &mut WorkerDispatch) -> CoreResult<()>;
    fn reply_closed(&mut self, turn: &str) -> CoreResult<bool>;
    fn starts_message(&self, seq: i64, message: Option<&str>) -> CoreResult<bool>;
    fn legacy_snapshot(&mut self, text: Option<&str>, at: &str) -> CoreResult<Option<ResultSnapshot>>;
    fn tool(&self, seq: i64, raw: &str) -> CoreResult<Option<(String, String, Option<String>)>>;
}

struct SqlDisplay<'a> {
    db: &'a Connection,
    session: &'a str,
    runtime: &'a str,
    cache: &'a mut HashMap<String, bool>,
    legacy_enabled: bool,
}

impl DisplayFacts for SqlDisplay<'_> {
    fn from_worker(&mut self, message: Option<&str>) -> CoreResult<bool> {
        from_worker(self.db, self.runtime, message, self.cache)
    }

    fn resolve(&self, seq: i64, kind: &str, raw: String) -> CoreResult<String> {
        journal::resolve(self.db, self.session, seq, kind, raw)
    }

    fn dispatch(&self, dispatch: &mut WorkerDispatch) -> CoreResult<()> {
        if !dispatch.update_only {
            dispatch.route = dispatch_route(self.db, self.runtime, &dispatch.worker_id, &dispatch.attempt_id)?;
            dispatch.role_label = dispatch_label(self.db, self.runtime, dispatch)?;
        }
        if let Some((status, reason)) = dispatch_outcome(self.db, self.runtime, dispatch)? {
            dispatch.terminal_status = Some(status.into());
            dispatch.terminal_reason = reason.map(str::to_owned);
        }
        Ok(())
    }

    fn reply_closed(&mut self, turn: &str) -> CoreResult<bool> {
        if let Some(closed) = self.cache.get(turn) {
            return Ok(*closed);
        }
        let updates = journal::tool_updates(self.db)?;
        let closed = self.db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {updates} WHERE session_id=?1
                AND tool_call_id=?2 AND json_extract(update_json,'$.sessionUpdate')='workspace_reply_closed')"),
            (self.session, format!("workspace-reply-closed:{turn}")),
            |row| row.get::<_, bool>(0),
        )?;
        self.cache.insert(turn.to_owned(), closed);
        Ok(closed)
    }

    fn starts_message(&self, seq: i64, message: Option<&str>) -> CoreResult<bool> {
        starts_message(self.db, self.session, seq, message)
    }

    fn legacy_snapshot(&mut self, text: Option<&str>, at: &str) -> CoreResult<Option<ResultSnapshot>> {
        if self.legacy_enabled {
            legacy_result_snapshot(self.db, self.runtime, text, at, self.cache)
        } else {
            Ok(None)
        }
    }

    fn tool(&self, seq: i64, raw: &str) -> CoreResult<Option<(String, String, Option<String>)>> {
        display(self.db, self.session, seq, raw)
    }
}

fn display_row(
    db: &Connection,
    session: &str,
    runtime: &str,
    source: &Source,
    closed_replies: &mut HashMap<String, bool>,
    legacy_enabled: bool,
    compact: bool,
) -> CoreResult<Option<HistoryRow>> {
    render_row(
        &mut SqlDisplay { db, session, runtime, cache: closed_replies, legacy_enabled },
        session,
        source,
        compact,
    )
}

fn render_row(
    facts: &mut impl DisplayFacts,
    session: &str,
    source: &Source,
    compact: bool,
) -> CoreResult<Option<HistoryRow>> {
    let (seq, kind, text, update, at, message) = source;
    // A worker's or reviewer's narration is not the task's conversation: it is read on that worker's own page. A row
    // left out is consumed like a hidden update, so paging never stalls on it.
    if kind == "agent_message" && facts.from_worker(message.as_deref())? {
        return Ok(None);
    }
    // Load bodies as the reader consumes their indexed rows. A page may end
    // at its byte limit before consuming every row returned by the query.
    let text = text
        .clone()
        .map(|text| facts.resolve(*seq, "text", text))
        .transpose()?;
    if is_legacy_language_notice(kind, text.as_deref()) {
        return Ok(None);
    }
    // Filter worker activity on the indexed call identity before reading
    // JSONL. Long worker output is only needed on that worker's page.
    let mut update_value = update
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    if let Some(meta) = &update_value {
        if facts.from_worker(field(meta, "toolCallId"))? {
            return Ok(None);
        }
    }
    let update = update
        .as_deref()
        .map(|raw| {
            if journal::is_reference("update", raw) {
                facts.resolve(*seq, "update", raw.to_owned()).map(Cow::Owned)
            } else {
                Ok(Cow::Borrowed(raw))
            }
        })
        .transpose()?;
    if let Some(Cow::Owned(raw)) = &update {
        let body: Value = serde_json::from_str(raw)?;
        if update_value.as_ref().and_then(|v| v.get("toolCallId")) != body.get("toolCallId") {
            return refuse("invalid_history_reference");
        }
        update_value = Some(body);
    }
    let worker_dispatch = update_value
        .as_ref()
        .filter(|update| {
            matches!(
                field(update, "sessionUpdate"),
                Some("workspace_worker_dispatch" | "workspace_worker_outcome")
            )
        })
        .and_then(|update| {
            let update_only = update["sessionUpdate"] == "workspace_worker_outcome";
            Some(WorkerDispatch {
                worker_id: field(update, "workerId")?.to_owned(),
                attempt_id: field(update, "attemptId")?.to_owned(),
                route: None,
                role_label: None,
                terminal_status: None,
                terminal_reason: None,
                update_only,
            })
        });
    let worker_dispatch = if let Some(mut dispatch) = worker_dispatch {
        facts.dispatch(&mut dispatch)?;
        Some(dispatch)
    } else {
        None
    };
    let verification_start = update_value
        .as_ref()
        .filter(|update| update["sessionUpdate"] == "workspace_verification_start")
        .and_then(|update| field(update, "runId"))
        .map(str::to_owned);
    let closed = update_value
        .as_ref()
        .filter(|update| update["sessionUpdate"] == "workspace_reply_closed")
        .and_then(|update| field(update, "replyTurn"));
    let (reply_turn, reply_closed) = if let Some(turn) = closed {
        (Some(turn.to_owned()), None)
    } else if let Some(turn) = message
        .as_deref()
        .and_then(|id| id.split_once(':'))
        .and_then(|(_, marker)| workspace_reply_turn(marker))
    {
        // A bookmark can reopen a historical page without the closing row.
        // Seek that exact marker once per turn through the retained call index.
        let is_closed = facts.reply_closed(turn)?;
        (Some(turn.to_owned()), is_closed.then_some(true))
    } else {
        (None, None)
    };
    let (kind, text, status) = if update_value.as_ref().is_some_and(|update| {
        update["sessionUpdate"] == "workspace_result_snapshot"
            || update["sessionUpdate"] == crate::lifecycle::runtime_pause::NOTICE
            || update["sessionUpdate"] == crate::workspace::COORDINATOR_SESSION_RECOVERED
    }) {
        (
            "system".into(),
            update_value
                .as_ref()
                .and_then(|update| update["text"].as_str().map(str::to_owned)),
            None,
        )
    } else if let Some(update) = update_value
        .as_ref()
        .filter(|update| update["sessionUpdate"] == "workspace_worker_refusal")
    {
        let text = match update["observation"].as_str() {
            Some("acp_refusal") => "The worker's engine declined this turn. Cortex stopped automatic attempts for this step.",
            Some("codex_warning") => "Codex displayed a safety warning. Cortex stopped automatic attempts for this step; the provider's reason was not confirmed.",
            Some("codex_warning_unbound") => "Codex displayed a possible safety warning that could not be tied to this turn. Cortex did not treat it as a refusal.",
            _ => return Ok(None),
        };
        ("system".into(), Some(text.into()), None)
    } else if closed.is_some() {
        (
            "system".into(),
            Some("Display update: Reply closed".into()),
            None,
        )
    } else if worker_dispatch.is_some() || verification_start.is_some() {
        ("system".into(), None, None)
    } else if kind == "update" {
        let Some((kind, text, status)) =
            facts.tool(*seq, update.as_deref().unwrap_or(""))?
        else {
            return Ok(None);
        };
        let text = if kind == "unknown" {
            None
        } else if compact && kind == "tool" {
            Some(compact_step(text, seq + 1))
        } else {
            Some(text)
        };
        (kind, text, status)
    } else {
        (
            if kind == "user_message" {
                "user"
            } else {
                "assistant"
            }
            .into(),
            if kind == "agent_message" {
                match text {
                    Some(text) if facts.starts_message(*seq, message.as_deref())? => {
                        Some(format!("{PARAGRAPH}{text}"))
                    }
                    text => text,
                }
            } else {
                text
            },
            None,
        )
    };
    let legacy_snapshot = if kind == "assistant" {
        facts.legacy_snapshot(text.as_deref(), at)?
    } else {
        None
    };
    let mut item = HistoryRow {
        history_id: format!(
            "wh_{}",
            &crate::digest(serde_json::to_string(&json!([session, seq]))?.as_bytes())[..32]
        ),
        sequence: ver(seq + 1)?,
        revision: ver(1)?,
        kind,
        text,
        tool_status: status,
        recorded_at: at.clone(),
        availability: "available".into(),
        worker_dispatch,
        verification_start,
        result_snapshot: update_value
            .as_ref()
            .and_then(|update| {
                let snapshot = update.get("resultSnapshot")?;
                Some(ResultSnapshot {
                    source_event_id: snapshot.get("sourceEventId")?.as_str()?.to_owned(),
                    version: ver(snapshot.get("version")?.as_str()?.parse::<i64>().ok()?).ok()?,
                })
            })
            .or(legacy_snapshot),
        reply_turn,
        reply_closed,
        question_context_sequence: None,
        through_sequence: None,
        reason: update_value
            .as_ref()
            .and_then(|update| match field(update, "sessionUpdate") {
                Some("workspace_worker_refusal") => Some("worker_refusal".into()),
                Some(crate::workspace::COORDINATOR_SESSION_RECOVERED) => {
                    Some("coordinator_session_recovered".into())
                }
                _ => None,
            }),
    };
    if item.text.is_none() && item.worker_dispatch.is_none() && item.verification_start.is_none() {
        item.availability = "unavailable".into();
        item.reason = Some("invalid_history_content".into());
    }
    if item
        .text
        .as_ref()
        .is_some_and(|s| s.chars().count() > workspace_protocol::TEXT_CHARACTERS)
    {
        item.text = None;
        item.availability = "unavailable".into();
        item.reason = Some("content_exceeds_wire_limit".into());
    }
    Ok(Some(item))
}
/// The bytes of one page's rows: the page stops before a row that would pass it, and a single row over it reads as
/// unavailable.
const PAGE_BYTES: usize = 58_000;
/// Adds `item` to a page holding `items` (`bytes` so far). False, and nothing added, when it would pass the bound.
fn fits(items: &mut Vec<HistoryRow>, bytes: &mut usize, mut item: HistoryRow) -> CoreResult<bool> {
    let size = serde_json::to_vec(&item)?.len();
    if *bytes + size > PAGE_BYTES && !items.is_empty() {
        return Ok(false);
    }
    if size > PAGE_BYTES {
        item.text = None;
        item.availability = "unavailable".into();
        item.reason = Some("content_exceeds_page_limit".into());
    }
    *bytes += serde_json::to_vec(&item)?.len() + 1;
    items.push(item);
    Ok(true)
}
/// The task's bound session, the runtime task its attempts are recorded under, and the page's cursor binding.
fn bound(db: &Connection, project: &str, p: &Page) -> CoreResult<(String, String, String)> {
    let e=row(db,"SELECT e.acp_session_id,e.runtime_task_id FROM workspace_executions e JOIN workspace_tasks t USING(task_id)
        WHERE t.project_id=? AND t.task_id=? AND (t.execution_id=e.execution_id OR t.execution_id IS NULL)", [project,&p.target])?.ok_or(CoreError::Refused("not_found"))?;
    let session = field(&e, "acp_session_id").unwrap_or("").to_owned();
    // Worker attempts are recorded under the runtime task, not the workspace task the page is asked for.
    let runtime = field(&e, "runtime_task_id").unwrap_or("").to_owned();
    let binding = cursor_binding(project, p, &session)?;
    Ok((session, runtime, binding))
}

fn cursor_binding(project: &str, p: &Page, session: &str) -> CoreResult<String> {
    Ok(crate::digest(
        serde_json::to_string(&json!([project, p.target, session, p.limit]))?.as_bytes(),
    ))
}
pub(super) fn page(db: &Connection, project: &str, p: &Page) -> CoreResult<ReadPage<HistoryRow>> {
    page_with(db, project, p, false)
}
pub(super) fn page_with(
    db: &Connection,
    project: &str,
    p: &Page,
    compact: bool,
) -> CoreResult<ReadPage<HistoryRow>> {
    let (backend, binding) = Backend::sql(db, project, p)?;
    forward_page(&backend, &binding, p, compact)
}

fn forward_page(
    backend: &Backend<'_, '_>,
    binding: &str,
    p: &Page,
    compact: bool,
) -> CoreResult<ReadPage<HistoryRow>> {
    let maximum = backend.maximum()?;
    let (high, after) = if let Some(c) = p.cursor.as_deref().filter(|c| c.starts_with("nt1.")) {
        // A forward (tail) cursor: every row written after the position it names, up to the newest row now.
        let fields: Vec<_> = c.split('.').collect();
        if fields.len() != 4 || fields[1] != binding {
            return refuse("invalid_cursor");
        }
        let after = fields[2]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        if after.to_string() != fields[2] || after < -1 {
            return refuse("invalid_cursor");
        }
        // The rows a reader already holds are gone or were written again: it must read the whole history afresh.
        if after > maximum || backend.anchor(after)? != fields[3] {
            return refuse("history_reset");
        }
        (maximum, after)
    } else if let Some(c) = &p.cursor {
        let fields: Vec<_> = c.split('.').collect();
        if fields.len() != 4 || fields[0] != "nh2" || fields[1] != binding {
            return refuse("invalid_cursor");
        }
        let high = fields[2]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        let after = fields[3]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        if high.to_string() != fields[2]
            || after.to_string() != fields[3]
            || after < 0
            || after > high
            || high > maximum
        {
            return refuse("invalid_cursor");
        }
        (high, after)
    } else {
        (maximum, -1)
    };
    let mut items = Vec::new();
    let mut consumed = after;
    let mut bytes = 256;
    let mut renderer = backend.renderer()?;
    let mut any = false;
    backend.forward(after, high, p.limit as usize, |rows| {
        for row in rows {
            let source = row?;
            any = true;
            if let Some(item) = backend.render(&mut renderer, &source, compact, true)? {
                if !fits(&mut items, &mut bytes, item)? {
                    break;
                }
            }
            consumed = source.0;
        }
        Ok(())
    })?;
    let next_cursor = if any && consumed < high {
        Some(format!("nh2.{binding}.{high}.{consumed}"))
    } else {
        None
    };
    // Everything up to `position` has been handed out (or deliberately left out); a later read continues after it.
    let position = if next_cursor.is_some() {
        consumed
    } else {
        high
    };
    let tail_cursor = Some(format!(
        "nt1.{binding}.{position}.{}",
        backend.anchor(position)?
    ));
    Ok(ReadPage {
        items,
        next_cursor,
        high_watermark: ver(high + 1)?,
        tail_cursor,
        prev_cursor: None,
        decision_revision: None,
    })
}
/// The conversation read from its end backwards (`history.earlier`). Without a cursor: the newest `limit` source rows
/// of the session, with the forward cursor (`tailCursor`) at the newest row, exactly as a complete forward read would
/// end, so later rows are read forward as before. With a backward cursor (`prevCursor`, `np1.`): the `limit` source
/// rows before the row it names. Rows are returned in source order and read exactly as a forward read returns them;
/// `prevCursor` names the first row consumed while earlier rows remain. A saved forward (`nt1.`) cursor also opens a
/// bounded page ending at its position. Every nonempty source page names a forward cursor at its newest consumed row.
/// A cursor of another project, task, session or page size is `invalid_cursor`. A position whose row is gone or
/// was written again is `history_reset`.
pub(super) fn earlier(
    db: &Connection,
    project: &str,
    p: &Page,
) -> CoreResult<ReadPage<HistoryRow>> {
    let (backend, binding) = Backend::sql(db, project, p)?;
    earlier_page(&backend, &binding, p)
}

fn earlier_page(
    backend: &Backend<'_, '_>,
    binding: &str,
    p: &Page,
) -> CoreResult<ReadPage<HistoryRow>> {
    let maximum = backend.maximum()?;
    let before = if let Some(c) = &p.cursor {
        let fields: Vec<_> = c.split('.').collect();
        if fields.len() != 4 || !matches!(fields[0], "np1" | "nt1") || fields[1] != binding {
            return refuse("invalid_cursor");
        }
        let position = fields[2]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        let forwards = fields[0] == "nt1";
        let minimum = if forwards { -1 } else { 1 };
        if position.to_string() != fields[2] || position < minimum {
            return refuse("invalid_cursor");
        }
        if position > maximum || backend.anchor(position)? != fields[3] {
            return refuse("history_reset");
        }
        if forwards {
            position + 1
        } else {
            position
        }
    } else {
        maximum + 1
    };
    let mut items = Vec::new();
    let mut consumed = before;
    let mut newest_consumed = None;
    let mut bytes = 256;
    let mut renderer = backend.renderer()?;
    let more = backend.backward(before, p.limit as usize + 1, |rows| {
        for _ in 0..p.limit {
            let Some(source) = rows.next().transpose()? else {
                return Ok(false);
            };
            if let Some(item) = backend.render(&mut renderer, &source, false, true)? {
                if !fits(&mut items, &mut bytes, item)? {
                    return Ok(true);
                }
            }
            consumed = source.0;
            newest_consumed.get_or_insert(consumed);
        }
        Ok(rows.next().transpose()?.is_some())
    })?;
    items.reverse();
    let prev_cursor = if more {
        Some(format!(
            "np1.{binding}.{consumed}.{}",
            backend.anchor(consumed)?
        ))
    } else {
        None
    };
    let tail_position = if p.cursor.is_none() {
        Some(maximum)
    } else {
        newest_consumed
    };
    let tail_cursor = match tail_position {
        Some(position) => Some(format!(
            "nt1.{binding}.{position}.{}",
            backend.anchor(position)?
        )),
        None => None,
    };
    Ok(ReadPage {
        items,
        next_cursor: None,
        high_watermark: ver(maximum + 1)?,
        tail_cursor,
        prev_cursor,
        decision_revision: None,
    })
}
/// Source rows `history.tail` reads for one request, and the largest text one joined row carries.
const TAIL_SCAN_ROWS: usize = 4_000;
const TAIL_JOIN_BYTES: usize = 24_000;
/// A display-update system row no reader shows (every reader skips it before any other use of the row).
fn tail_inert(row: &HistoryRow) -> bool {
    row.kind == "system"
        && row
            .text
            .as_deref()
            .is_some_and(|t| t.starts_with("Display update:"))
        && row.text.as_deref() != Some("Display update: Reply closed")
        && row.worker_dispatch.is_none()
        && row.result_snapshot.is_none()
        && row.verification_start.is_none()
        && row.reason.as_deref() != Some("worker_refusal")
}
/// Whether `next` continues the text of `held`, the row before it, exactly as a reader that concatenates adjacent text
/// rows of one reply turn would continue it.
fn tail_joins(held: &HistoryRow, next: &HistoryRow, breaks: &[i64]) -> bool {
    // A decision card at a position between the two ends the text above it.
    let last = held.through_sequence.unwrap_or(held.sequence).get();
    !breaks
        .iter()
        .any(|b| *b >= last && *b < next.sequence.get())
        && held.kind == "assistant"
        && next.kind == "assistant"
        && held.availability == "available"
        && next.availability == "available"
        && held.text.is_some()
        && next.text.is_some()
        && held.reply_turn == next.reply_turn
        && held.question_context_sequence == next.question_context_sequence
        && held.worker_dispatch.is_none()
        && next.worker_dispatch.is_none()
        && held.result_snapshot.is_none()
        && next.result_snapshot.is_none()
}
/// Join adjacent text fragments in source order. The joined row keeps the first fragment's identity and position, and
/// names the last fragment's sequence; a blank fragment that would start a reply is dropped, as readers skip it.
fn tail_assemble(rows: Vec<HistoryRow>, breaks: &[i64]) -> CoreResult<Vec<HistoryRow>> {
    let mut out: Vec<HistoryRow> = Vec::new();
    for row in rows {
        if let Some(held) = out.last_mut() {
            if tail_joins(held, &row, breaks)
                && held.text.as_deref().unwrap_or("").len()
                    + row.text.as_deref().unwrap_or("").len()
                    <= TAIL_JOIN_BYTES
            {
                held.text
                    .as_mut()
                    .unwrap()
                    .push_str(row.text.as_deref().unwrap());
                held.through_sequence = Some(row.sequence);
                held.reply_closed = held.reply_closed.or(row.reply_closed);
                continue;
            }
        }
        if row.kind == "assistant" && row.text.as_deref().is_some_and(|t| t.trim().is_empty()) {
            continue;
        }
        out.push(row);
    }
    Ok(out)
}
/// The conversation read from its end backwards for display (`history.tail`). It reads `history.earlier`'s positions and
/// cursors, but `limit` counts the rows a reader shows: rows no reader shows are left out and adjacent text fragments of
/// one reply are joined into one row, so a reply stored as hundreds of fragments, or a tail of service updates, is one
/// short page. A page reads whole replies (it stops inside one only at the byte or scan bound) and never more than
/// `TAIL_SCAN_ROWS` source rows, through the same indexed seeks as `history.earlier`.
#[cfg(test)]
pub(super) fn tail(
    db: &Connection,
    project: &str,
    p: &Page,
    breaks: &[i64],
) -> CoreResult<ReadPage<HistoryRow>> {
    tail_with(db, project, p, breaks, false)
}
pub(super) fn tail_with(
    db: &Connection,
    project: &str,
    p: &Page,
    breaks: &[i64],
    compact: bool,
) -> CoreResult<ReadPage<HistoryRow>> {
    let (backend, binding) = Backend::sql(db, project, p)?;
    tail_page(&backend, &binding, p, breaks, compact)
}

fn tail_page(
    backend: &Backend<'_, '_>,
    binding: &str,
    p: &Page,
    breaks: &[i64],
    compact: bool,
) -> CoreResult<ReadPage<HistoryRow>> {
    let maximum = backend.maximum()?;
    let before = if let Some(c) = &p.cursor {
        let fields: Vec<_> = c.split('.').collect();
        if fields.len() != 4 || !matches!(fields[0], "np1" | "nt1") || fields[1] != binding {
            return refuse("invalid_cursor");
        }
        let position = fields[2]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        let forwards = fields[0] == "nt1";
        if position.to_string() != fields[2] || position < if forwards { -1 } else { 1 } {
            return refuse("invalid_cursor");
        }
        if position > maximum || backend.anchor(position)? != fields[3] {
            return refuse("history_reset");
        }
        if forwards {
            position + 1
        } else {
            position
        }
    } else {
        maximum + 1
    };
    let mut renderer = backend.renderer()?;
    // Newest first, with the source position each row came from.
    let mut kept: Vec<HistoryRow> = Vec::new();
    let (mut units, mut estimate) = (0usize, 256usize);
    let (mut consumed, mut newest_consumed) = (before, None);
    let limit = p.limit as usize;
    let more = backend.backward(before, TAIL_SCAN_ROWS + 1, |rows| {
    for _ in 0..TAIL_SCAN_ROWS {
        let Some(source) = rows.next().transpose()? else {
            return Ok(false);
        };
        let item = backend.render(&mut renderer, &source, compact, true)?
            .filter(|item| !tail_inert(item));
        if let Some(item) = item {
            // The page is full once it holds `limit` rows or its bytes, and only a row that starts another reply
            // (or nothing can be added) ends it.
            let continues = kept
                .last()
                .is_some_and(|later| tail_joins(&item, later, breaks));
            if !continues && (units >= limit || estimate > PAGE_BYTES * 3 / 2) {
                return Ok(true);
            }
            if !continues {
                units += 1;
            }
            estimate += item.text.as_deref().map_or(0, str::len) + if continues { 0 } else { 400 };
            kept.push(item);
        }
        consumed = source.0;
        newest_consumed.get_or_insert(consumed);
    }
        Ok(rows.next().transpose()?.is_some())
    })?;
    kept.reverse();
    let assembled = tail_assemble(kept, breaks)?;
    // The page keeps the newest rows that fit; an older one is read by the next page.
    let mut items = Vec::new();
    let mut bytes = 256;
    let mut oldest_kept: Option<i64> = None;
    let mut dropped = false;
    for item in assembled.into_iter().rev() {
        let at = item.sequence.get() - 1;
        if !fits(&mut items, &mut bytes, item)? {
            dropped = true;
            break;
        }
        oldest_kept = Some(at);
    }
    if let (true, Some(at)) = (dropped, oldest_kept) {
        consumed = at;
    }
    items.reverse();
    let prev_cursor = if dropped || more {
        Some(format!(
            "np1.{binding}.{consumed}.{}",
            backend.anchor(consumed)?
        ))
    } else {
        None
    };
    let tail_position = if p.cursor.is_none() {
        Some(maximum)
    } else {
        newest_consumed
    };
    let tail_cursor = match tail_position {
        Some(position) => Some(format!(
            "nt1.{binding}.{position}.{}",
            backend.anchor(position)?
        )),
        None => None,
    };
    Ok(ReadPage {
        items,
        next_cursor: None,
        high_watermark: ver(maximum + 1)?,
        tail_cursor,
        prev_cursor,
        decision_revision: None,
    })
}
/// The newest display position of a session: each table's own maximum through its (session, seq) index.
const MAXIMUM_SQL: &str = "SELECT max(coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?2),-1))";
// These are the same two indexed end seeks used by MAXIMUM_SQL. Only the
// current delta's bounded task IDs participate; no history bodies are read.
const HEADS_SQL: &str = "
    SELECT t.task_id, e.execution_id,
           max(coalesce((SELECT seq FROM host_transcript WHERE session_id=e.acp_session_id ORDER BY seq DESC LIMIT 1),-1),
               coalesce((SELECT seq FROM host_updates WHERE session_id=e.acp_session_id ORDER BY seq DESC LIMIT 1),-1)),
           NOT EXISTS(SELECT 1 FROM pending_questions q WHERE q.task_id=e.runtime_task_id)
    FROM json_each(?1) ids
    CROSS JOIN workspace_tasks t ON t.task_id=ids.value AND t.project_id=?2
    CROSS JOIN workspace_executions e ON e.execution_id=t.execution_id AND e.task_id=t.task_id
    CROSS JOIN acp_host_sessions s ON s.session_id=e.acp_session_id AND s.task_id=e.runtime_task_id AND s.project_root=?3";

/// One conversation row, whole (`history.step`): the row with the wire `sequence` named, read as a forward page reads
/// it, with the call's full input, output and edit text, as a page of that one row.
pub(super) fn step(
    db: &Connection,
    project: &str,
    t: &workspace_protocol::core::StepTarget,
) -> CoreResult<ReadPage<HistoryRow>> {
    let p = Page {
        target: t.target.clone(),
        cursor: None,
        limit: 1,
    };
    let (session, runtime, _) = bound(db, project, &p)?;
    let session = session.as_str();
    let maximum: i64 = db.query_row(MAXIMUM_SQL, [session, session], |r| r.get(0))?;
    let seq = t.sequence.get() - 1;
    if seq > maximum {
        return refuse("not_found");
    }
    let source = db
        .query_row(FORWARD_SQL, (session, seq - 1, seq, 1), source_row)
        .optional()?
        .ok_or(CoreError::Refused("not_found"))?;
    let legacy_enabled = legacy_history_available(db, &runtime)?;
    let item = display_row(
        db,
        session,
        &runtime,
        &source,
        &mut HashMap::new(),
        legacy_enabled,
        false,
    )?
    .ok_or(CoreError::Refused("not_found"))?;
    Ok(ReadPage {
        items: vec![item],
        next_cursor: None,
        high_watermark: ver(maximum + 1)?,
        tail_cursor: None,
        prev_cursor: None,
        decision_revision: None,
    })
}
pub(super) enum FilePage {
    Forward(bool),
    Earlier,
    Tail(bool),
}

pub(super) fn file_page(
    file: &crate::store::FileHistory<'_>,
    project: &str,
    p: &Page,
    style: FilePage,
    breaks: &[i64],
) -> CoreResult<ReadPage<HistoryRow>> {
    let (backend, binding) = Backend::file(file, project, p)?;
    match style {
        FilePage::Forward(compact) => forward_page(&backend, &binding, p, compact),
        FilePage::Earlier => earlier_page(&backend, &binding, p),
        FilePage::Tail(compact) => tail_page(&backend, &binding, p, breaks, compact),
    }
}

pub(super) fn file_step(
    file: &crate::store::FileHistory<'_>,
    project: &str,
    target: &workspace_protocol::core::StepTarget,
) -> CoreResult<ReadPage<HistoryRow>> {
    let p = Page {
        target: target.target.clone(),
        cursor: None,
        limit: 1,
    };
    let (backend, _) = Backend::file(file, project, &p)?;
    let maximum = backend.maximum()?;
    let seq = target.sequence.get() - 1;
    if seq > maximum {
        return refuse("not_found");
    }
    let source = backend.forward(seq - 1, seq, 1, |rows| rows.next().transpose())?
        .ok_or(CoreError::Refused("not_found"))?;
    let item = backend.render(&mut backend.renderer()?, &source, false, false)?
        .ok_or(CoreError::Refused("not_found"))?;
    Ok(ReadPage {
        items: vec![item],
        next_cursor: None,
        high_watermark: ver(maximum + 1)?,
        tail_cursor: None,
        prev_cursor: None,
        decision_revision: None,
    })
}

pub(super) fn heads(
    db: &Connection,
    project: &str,
    root: &str,
    ids: &[&str],
) -> CoreResult<Vec<workspace_protocol::read::HistoryHead>> {
    if ids.is_empty() || ids.len() > workspace_protocol::read::HISTORY_HEAD_LIMIT {
        return Ok(Vec::new());
    }
    let encoded = serde_json::to_string(ids)?;
    let mut stmt = db.prepare(HEADS_SQL)?;
    let mut rows = stmt.query((encoded, project, root))?;
    let mut heads = Vec::new();
    while let Some(row) = rows.next()? {
        let maximum: i64 = row.get(2)?;
        let Some(position) = maximum.checked_add(1) else {
            continue;
        };
        heads.push(workspace_protocol::read::HistoryHead {
            task_id: row.get(0)?,
            execution_id: row.get(1)?,
            position: ver(position)?,
            questions_empty: row.get(3)?,
        });
    }
    Ok(heads)
}
// Keep the two branches in the original tie order, reversed for backward
// reads. UNION ALL preserves both rows and uses the two session indexes.
const FORWARD_SQL: &str = "
    SELECT seq,kind,text,NULL,created_at,message_id FROM host_transcript
    WHERE session_id=?1 AND seq>?2 AND seq<=?3
    UNION ALL
    SELECT seq,'update',NULL,update_json,created_at,NULL FROM host_updates
    WHERE session_id=?1 AND seq>?2 AND seq<=?3
    ORDER BY seq LIMIT ?4";
const BACKWARD_SQL: &str = "
    SELECT seq,'update',NULL,update_json,created_at,NULL FROM host_updates
    WHERE session_id=?1 AND seq<?2 AND seq>-1
    UNION ALL
    SELECT seq,kind,text,NULL,created_at,message_id FROM host_transcript
    WHERE session_id=?1 AND seq<?2 AND seq>-1
    ORDER BY seq DESC LIMIT ?3";
const ANCHOR_SQL: &str = "SELECT created_at FROM host_transcript WHERE session_id=?1 AND seq=?2 UNION ALL SELECT created_at FROM host_updates WHERE session_id=?1 AND seq=?2";
/// What a forward cursor checks its position against: the recorded time of the row at that position, so a history that
/// was removed or written again under the same positions is detected instead of continued. `0` before the first row.
fn anchor(db: &Connection, session: &str, position: i64) -> CoreResult<String> {
    if position < 0 {
        return Ok("0".into());
    }
    let at = db
        .prepare(ANCHOR_SQL)?
        .query_map(rusqlite::params![session, position], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    anchor_digest(position, &at)
}

fn anchor_digest(position: i64, at: &[String]) -> CoreResult<String> {
    Ok(crate::digest(serde_json::to_string(&json!([position, at]))?.as_bytes())[..16].to_owned())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        fixture_with(Connection::open_in_memory().unwrap())
    }

    fn fixture_with(db: Connection) -> Connection {
        db.execute_batch(
            "CREATE TABLE workspace_tasks(task_id TEXT, project_id TEXT, execution_id TEXT);
             CREATE TABLE workspace_executions(execution_id TEXT, task_id TEXT, runtime_task_id TEXT, acp_session_id TEXT);
             CREATE TABLE host_transcript(session_id TEXT, seq INTEGER, kind TEXT, text TEXT, message_id TEXT, created_at TEXT);
             CREATE TABLE host_updates(session_id TEXT, seq INTEGER, update_json TEXT, created_at TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT, attempt_id TEXT, role_id TEXT);
             INSERT INTO delegation_provisioning VALUES ('r','xa_c','orchestrator'),('r','xa_w','worker-mobile-dev'),('t','xa_t','worker-mobile-dev');
             INSERT INTO workspace_tasks VALUES ('t','p','e');
             INSERT INTO workspace_executions VALUES ('e','t','r','s');",
        )
        .unwrap();
        db
    }

    #[test]
    fn coordinator_session_recovery_is_a_localized_system_notice_in_history() {
        let db = fixture();
        db.execute_batch(
            r#"CREATE TABLE acp_host_sessions(session_id TEXT, client_info TEXT);
               INSERT INTO acp_host_sessions VALUES ('s','{"name":"cortex-native"}');
               CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT);
               INSERT INTO runtime_events VALUES
                 (1,'r','NATIVE_TASK_SETTINGS','{"settings":{"language":"ru"}}'),
                 (2,'r','COORDINATOR_SESSION_PATH','{"path":"fresh","reason":"session_not_found"}');"#,
        )
        .unwrap();
        crate::workspace::record_coordinator_session_recovered_tx(&db, "r", 2).unwrap();
        let page = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 100,
            },
        )
        .unwrap();
        assert_eq!(page.items.len(), 1);
        let notice = &page.items[0];
        assert_eq!(notice.kind, "system");
        assert_eq!(
            notice.reason.as_deref(),
            Some("coordinator_session_recovered")
        );
        assert!(notice.text.as_deref().unwrap().starts_with("Движок не нашёл"));
    }

    #[test]
    fn conversation_reads_journal_bodies_and_the_first_update_of_a_long_call() {
        use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!("history-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let scratch = Scratch(path);
        let db = fixture_with(Connection::open(scratch.0.join("history.sqlite3")).unwrap());
        db.execute_batch(
            "CREATE INDEX host_transcript_by_message ON host_transcript(session_id,kind,message_id);
             CREATE INDEX host_updates_by_call ON host_updates(session_id,json_extract(update_json,'$.toolCallId'),seq)
             WHERE json_valid(update_json);",
        )
        .unwrap();

        let narration = "Сохранённый текст\n".repeat(90);
        let marker = journal::store_body(&db, "s", 0, "text", &narration).unwrap();
        let owner_message = "Review the output.";
        let owner_marker = journal::store_body(&db, "s", 1, "text", owner_message).unwrap();
        assert!(journal::is_reference("text", &marker));
        assert!(journal::is_reference("text", &owner_marker));
        db.execute(
            "INSERT INTO host_transcript VALUES
             ('s',0,'agent_message',?1,'xa_c:message','now'),
             ('s',1,'user_message',?2,NULL,'now')",
            (&marker, &owner_marker),
        )
        .unwrap();

        let output = "command output\n".repeat(100);
        let first = json!({
            "sessionUpdate":"tool_call", "toolCallId":"long", "status":"pending",
            "title":"Run", "kind":"execute", "rawInput":{"command":"ls"}, "rawOutput":output
        })
        .to_string();
        let first = journal::store_body(&db, "s", 2, "update", &first).unwrap();
        assert!(journal::is_reference("update", &first));
        db.execute("INSERT INTO host_updates VALUES ('s',2,?,'now')", [&first])
            .unwrap();
        let update = json!({
            "sessionUpdate":"tool_call_update", "toolCallId":"long", "status":"completed"
        })
        .to_string();
        let last = 2 + PRIOR as i64;
        for seq in 3..=last {
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                (seq, &update),
            )
            .unwrap();
        }
        let summary = "The check completed.";
        let snapshot = json!({
            "sessionUpdate":"workspace_result_snapshot", "text":summary,
            "resultSnapshot":{"sourceEventId":"42","version":"1"}
        })
        .to_string();
        let snapshot = journal::store_body(&db, "s", last + 1, "update", &snapshot).unwrap();
        assert!(journal::is_reference("update", &snapshot));
        db.execute(
            "INSERT INTO host_updates VALUES ('s',?,?,'now')",
            (last + 1, &snapshot),
        )
        .unwrap();

        let page = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 3,
            },
        )
        .unwrap();
        assert_eq!(page.items[0].text.as_deref(), Some(narration.as_str()));
        assert_eq!(page.items[1].text.as_deref(), Some(owner_message));
        let read_step = |seq| {
            super::step(
                &db,
                "p",
                &workspace_protocol::core::StepTarget {
                    target: "t".into(),
                    sequence: ver(seq + 1).unwrap(),
                },
            )
            .unwrap()
        };
        let tool_step = read_step(last);
        let item = &tool_step.items[0];
        let detail: Value = serde_json::from_str(
            item.text
                .as_deref()
                .unwrap()
                .strip_prefix(STEP_PREFIX)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(item.tool_status.as_deref(), Some("completed"));
        assert_eq!(detail["command"], "ls");
        assert_eq!(detail["output"], output);

        let snapshot_step = read_step(last + 1);
        let item = &snapshot_step.items[0];
        assert_eq!(item.text.as_deref(), Some(summary));
        assert_eq!(item.result_snapshot.as_ref().unwrap().source_event_id, "42");
    }

    #[test]
    fn an_opencode_code_mode_step_names_its_calls_or_says_it_is_a_script() {
        let db = fixture();
        let mut seq = 0;
        let mut step = |code: &str| {
            let raw = json!({"sessionUpdate":"tool_call_update","status":"completed","kind":"other",
                "title":"worker-code-reviewer: execute","toolCallId":format!("xa_w:call-{seq}"),"rawInput":{"code":code}});
            seq += 1;
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                (seq, raw.to_string()),
            )
            .unwrap();
            let (text, _) = tool_step(&db, "s", seq, &raw.to_string()).unwrap().unwrap();
            serde_json::from_str::<Value>(text.strip_prefix(STEP_PREFIX).unwrap()).unwrap()
        };
        let reads = step("await tools.cortex.project_read({ path: \"src/a.rs\" });");
        assert_eq!(reads["script"], true);
        assert_eq!(reads["calls"][0]["tool"], "project_read");
        assert_eq!(reads["calls"][0]["path"], "src/a.rs");
        let pure = step("return 1 + 1;");
        assert_eq!(pure["script"], true);
        assert!(pure.get("calls").is_none());
        // Codex and Claude shell calls (kind execute) are not wrappers.
        let raw = json!({"sessionUpdate":"tool_call","kind":"execute","title":"worker-x: execute","toolCallId":"xa_w:c2","rawInput":{"command":"ls"}});
        db.execute(
            "INSERT INTO host_updates VALUES ('s',9,?,'now')",
            [raw.to_string()],
        )
        .unwrap();
        let (text, _) = tool_step(&db, "s", 9, &raw.to_string()).unwrap().unwrap();
        assert!(!text.contains("\"script\""));
    }

    #[test]
    fn history_hides_only_exact_question_narration_bracketed_by_the_same_turn() {
        let db = fixture();
        db.execute_batch(
            "ALTER TABLE delegation_provisioning ADD COLUMN channel_id TEXT;
             UPDATE delegation_provisioning SET channel_id='c' WHERE attempt_id='xa_c';
             CREATE INDEX host_transcript_by_message ON host_transcript(session_id,kind,message_id);
             CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT,
                 payload_json TEXT, created_at TEXT);
             CREATE TABLE runtime_requests(task_id TEXT, actor TEXT, operation TEXT, result_json TEXT);
             CREATE TABLE pending_questions(task_id TEXT, id TEXT, answered_at TEXT);
             CREATE INDEX runtime_events_type ON runtime_events(type,task_id,id);
             CREATE INDEX runtime_events_settled_channel_time ON runtime_events(task_id,json_extract(payload_json,'$.channel_id'),created_at) WHERE type='NATIVE_TURN_SETTLED';
             CREATE INDEX runtime_requests_by_operation ON runtime_requests(task_id,actor,operation);
             INSERT INTO runtime_events VALUES
               (1,'r','USER_QUESTION_REQUESTED',
                json_object('channel_id','c','question_id','q',
                 'workspace_conversation_anchor',json_object('session','s','sequence',0)),'02'),
               (2,'r','NATIVE_TURN_SETTLED',json_object('channel_id','c','stop_reason','end_turn'),'07'),
               (3,'r','USER_ANSWER_RECEIVED',json_object('question_id','q'),'08');",
        )
        .unwrap();
        for (seq, text, id, at) in [
            (
                0,
                "Я задал вам вопрос о том, как продолжать задачу.",
                "before",
                "01",
            ),
            (1, "Я задал вам вопрос о том, ", "ack", "03"),
            (2, "как продолжать задачу.", "ack", "04"),
            (
                3,
                "Я задал вам вопрос о том, как продолжать задачу.",
                "mixed",
                "05",
            ),
            (4, "\n\nТесты завершились.", "mixed", "06"),
            (
                5,
                "Я задал вам вопрос о том, как продолжать задачу.",
                "after",
                "09",
            ),
        ] {
            db.execute(
                "INSERT INTO host_transcript VALUES ('s',?,'agent_message',?,?,?)",
                (seq, text, format!("xa_c:{id}"), at),
            )
            .unwrap();
        }
        let page = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 20,
            },
        )
        .unwrap();
        let positions: Vec<_> = page.items.iter().map(|row| row.sequence.get()).collect();
        assert_eq!(positions, [1, 4, 5, 6]);
        // The substantive mixed message belongs to the exact bracketed coordinator turn; the earlier and later
        // messages do not. This survives paging because it is derived from the complete stored message identity.
        assert_eq!(
            page.items
                .iter()
                .map(|row| row.question_context_sequence.map(|v| v.get()))
                .collect::<Vec<_>>(),
            [None, Some(0), Some(0), None]
        );
        for seq in 10..160 {
            db.execute("INSERT INTO host_transcript VALUES ('s',?,'agent_message','context','xa_c:long','05')", [seq]).unwrap();
        }
        let source = (
            10,
            "agent_message".to_owned(),
            Some("context".to_owned()),
            None,
            "05".to_owned(),
            Some("xa_c:long".to_owned()),
        );
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap()
                .map(|v| v.get()),
            Some(0)
        );
        db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.channel_id') WHERE id=1", []).unwrap();
        db.execute("INSERT INTO runtime_requests VALUES ('r','c','user_question_request',json_object('question_id','q'))", []).unwrap();
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap()
                .map(|v| v.get()),
            Some(0)
        );
        db.execute("INSERT INTO pending_questions VALUES ('r','q','04')", [])
            .unwrap();
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap(),
            None
        );
        db.execute("DELETE FROM pending_questions", []).unwrap();
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.questions',json_array(json_object('question_id','q'),json_object('question_id','q2'))) WHERE id=1", []).unwrap();
        db.execute("INSERT INTO pending_questions VALUES ('r','q2','04')", [])
            .unwrap();
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap(),
            None
        );
        db.execute(
            "UPDATE pending_questions SET answered_at='06' WHERE id='q2'",
            [],
        )
        .unwrap();
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap()
                .map(|v| v.get()),
            Some(0)
        );
        db.execute("DELETE FROM pending_questions", []).unwrap();
        db.execute("UPDATE runtime_events SET created_at='05' WHERE id=2", [])
            .unwrap();
        assert_eq!(
            LegacyQuestionNarration::new(&db)
                .unwrap()
                .context(&db, "s", "r", &source)
                .unwrap(),
            None
        );
        db.execute(
            "DELETE FROM host_transcript WHERE message_id='xa_c:long'",
            [],
        )
        .unwrap();
        db.execute("DROP INDEX host_transcript_by_message", [])
            .unwrap();
        let unindexed = earlier(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 20,
            },
        )
        .unwrap();
        assert_eq!(unindexed.items.len(), 6);
    }

    #[test]
    fn a_workspace_reply_recovers_its_closed_boundary_outside_the_page() {
        let db = fixture();
        let turn = "aaaaaaaaaaaaaaaaaaaaaaaa";
        db.execute(
            "INSERT INTO host_transcript VALUES ('s',0,'agent_message','Hello','xa_c:!workspace-turn:aaaaaaaaaaaaaaaaaaaaaaaa:msg','now')",
            [],
        ).unwrap();
        let read = || {
            page(
                &db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor: None,
                    limit: 1,
                },
            )
            .unwrap()
        };
        let first = read();
        assert_eq!(first.items[0].reply_turn.as_deref(), Some(turn));
        assert_eq!(first.items[0].reply_closed, None);
        db.execute(
            "INSERT INTO host_updates VALUES ('s',1,?,'now')",
            [
                json!({"sessionUpdate":"workspace_reply_closed","replyTurn":turn,
                "toolCallId":format!("workspace-reply-closed:{turn}")})
                .to_string(),
            ],
        )
        .unwrap();
        let closed = read();
        assert_eq!(closed.items.len(), 1);
        assert_eq!(closed.items[0].reply_turn.as_deref(), Some(turn));
        assert_eq!(closed.items[0].reply_closed, Some(true));
        assert_eq!(closed.items[0].text.as_deref(), Some("Hello"));
    }

    #[test]
    fn history_hides_retained_language_notices_without_changing_user_text() {
        let db = fixture();
        let ru = "\n[Часть сообщения скрыта: ответ был дан на другом языке.]\n";
        let en = "\n[Part of the message was withheld because it was written in a different language.]\n";
        for (seq, kind, text) in [
            (0, "agent_message", "Результат готов."),
            (1, "agent_message", ru),
            (2, "agent_message", en),
            (3, "user_message", ru),
        ] {
            db.execute(
                "INSERT INTO host_transcript VALUES ('s',?,?,?,'xa_c:message','now')",
                (seq, kind, text),
            )
            .unwrap();
        }
        let result = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 20,
            },
        )
        .unwrap();
        assert_eq!(
            result
                .items
                .iter()
                .map(|row| row.text.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["Результат готов.", ru]
        );
    }

    #[test]
    fn command_output_ref_on_conversation_is_a_namespaced_receipt_only() {
        let db = fixture();
        let reference = json!({"attemptId":"xa_c","toolCallRef":"native-command:fixture"});
        for (seq, call) in [
            (0, "cortex-broker:xa_c:native-command:fixture"),
            (1, "xa_c:native-command:fixture"),
        ] {
            let update = json!({"sessionUpdate":"tool_call","toolCallId":call,
                "title":"mcp__cortex__command_run","kind":"execute","status":"completed",
                "commandOutputRef":reference,"large_output_id":"never-projected",
                "rawOutput":"not a retained display field"});
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                (seq, update.to_string()),
            )
            .unwrap();
        }
        let request = Page {
            target: "t".into(),
            cursor: None,
            limit: 20,
        };
        let result = page(&db, "p", &request).unwrap();
        let get = |n: usize| -> Value {
            serde_json::from_str(
                result.items[n]
                    .text
                    .as_deref()
                    .unwrap()
                    .strip_prefix("Workspace step: ")
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(get(0)["commandOutputRef"], reference);
        assert!(get(0).get("output").is_none());
        assert!(get(0).get("large_output_id").is_none());
        assert!(get(1).get("commandOutputRef").is_none());
    }

    #[test]
    fn native_command_text_distinguishes_missing_from_captured_empty_in_feed_steps() {
        let db = fixture();
        for (index, (fields, expected)) in [
            (json!({}), None),
            (json!({"rawOutput":null,"content":[]}), None),
            (json!({"rawOutput":{"exit_code":0},"content":[{"type":"terminal","terminalId":"term"}]}), None),
            (json!({"rawOutput":""}), Some("")),
            (json!({"raw_output":{"stdout":""}}), Some("")),
            (json!({"content":[{"type":"content","content":{"type":"text","text":""}}]}), Some("")),
            (json!({"rawOutput":"","content":[{"type":"content","content":{"type":"text","text":"recorded"}}]}), Some("recorded")),
        ]
        .into_iter()
        .enumerate()
        {
            let call = format!("xa_c:exec-{index}");
            let initial = json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"Bash",
                "kind":"execute","status":"in_progress","rawInput":{"command":"printf ''"}});
            let mut settled = json!({"sessionUpdate":"tool_call_update","toolCallId":call,
                "status":"completed"});
            settled
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let first = (index * 2) as i64;
            let updates = [initial.to_string(), settled.to_string()];
            for (seq, update) in (first..).zip(&updates) {
                db.execute("INSERT INTO host_updates VALUES ('s',?,?,'now')", (seq, update))
                    .unwrap();
            }

            // The native worker page uses this batched entry point for the same step.
            let worker = tool_step_from(&db, "s", first + 1, &updates[1], &call, &updates)
                .unwrap()
                .unwrap();
            let items = page(
                &db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor: None,
                    limit: 100,
                },
            )
            .unwrap()
            .items;
            let waiting = items[index * 2].text.as_deref().unwrap();
            let completed = items[index * 2 + 1].text.as_deref().unwrap();
            let decode = |step: &str| -> Value {
                serde_json::from_str(step.strip_prefix("Workspace step: ").unwrap()).unwrap()
            };
            assert_eq!(decode(waiting)["status"], "in_progress");
            assert!(decode(waiting).get("output").is_none(), "{waiting}");
            assert_eq!(completed, worker.0);
            assert_eq!(worker.1.as_deref(), Some("completed"));
            let done = decode(completed);
            assert_eq!(done["status"], "completed");
            assert_eq!(
                done.get("output"),
                expected.map(|s| json!(s)).as_ref(),
                "{done}"
            );
        }
    }

    #[test]
    fn historical_dispatch_role_and_terminal_status_survive_a_retry() {
        let db = retained(0);
        db.execute_batch(crate::store::schema::READ_INDEXES)
            .unwrap();
        db.execute_batch("DELETE FROM host_updates;
          INSERT INTO acp_host_sessions VALUES ('s','/p','r','{\"name\":\"cortex-native\"}','{}','[]','now',NULL);
          INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
          ('r','NATIVE_ATTEMPT_DELIVERY','runtime','{\"role\":\"worker\",\"profile\":\"worker-general\",\"attempt\":\"old\",\"assignment_ref\":\"a\",\"competency_modules\":[{\"id\":\"data\"},{\"id\":\"mobile\"}]}','now'),
          ('r','WORKER_COMPLETED','runtime','{\"attempt_id\":\"new\",\"assignment_ref\":\"a\"}','now'),
          ('r','WORKER_COMPLETED','runtime','{\"attempt_id\":\"old\",\"assignment_ref\":\"b\"}','now');").unwrap();
        crate::workspace::record_worker_conversation_dispatch_tx(&db, "r", "a", "old", "now")
            .unwrap();
        let request = Page {
            target: "t".into(),
            cursor: None,
            limit: 10,
        };
        let before = page(&db, "p", &request).unwrap();
        let first = before.items[0].worker_dispatch.as_ref().unwrap();
        assert_eq!(first.role_label.as_deref(), Some("Mobile + Data developer"));
        assert!(first.terminal_status.is_none());
        db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
            VALUES ('r','WORKER_FAILED','runtime','{\"attempt_id\":\"old\",\"assignment_ref\":\"a\"}','now')", []).unwrap();
        crate::workspace::record_worker_conversation_outcome_tx(&db, "r", "a", "old").unwrap();
        crate::workspace::record_worker_conversation_dispatch_tx(&db, "r", "a", "new", "now")
            .unwrap();
        let after = page(&db, "p", &request).unwrap();
        let historical = after.items[0].worker_dispatch.as_ref().unwrap();
        assert_eq!(historical.terminal_status.as_deref(), Some("failed"));
        assert_eq!(historical.role_label, first.role_label);
        let tail = page(
            &db,
            "p",
            &Page {
                cursor: before.tail_cursor,
                ..request
            },
        )
        .unwrap();
        let marker = tail.items[0].worker_dispatch.as_ref().unwrap();
        assert!(marker.update_only);
        assert_eq!(
            (&marker.worker_id, &marker.attempt_id),
            (&first.worker_id, &first.attempt_id)
        );
        assert_eq!(marker.terminal_status.as_deref(), Some("failed"));
        let retry = tail.items[1].worker_dispatch.as_ref().unwrap();
        assert!(!retry.update_only && retry.role_label.is_none());
        assert_eq!(retry.terminal_status.as_deref(), Some("completed"));
        db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
            VALUES ('r','WORKER_COMPLETED','runtime','{\"attempt_id\":\"old\",\"assignment_ref\":\"a\"}','now')", []).unwrap();
        assert!(dispatch_outcome(&db, "r", first).unwrap().is_none());
    }

    #[test]
    fn historical_dispatch_reads_exact_attempt_ending_without_a_result() {
        let db = retained(0);
        db.execute_batch("DELETE FROM host_updates;
          INSERT INTO acp_host_sessions VALUES ('s','/p','r','{\"name\":\"cortex-native\"}','{}','[]','now',NULL);").unwrap();
        for (assignment, attempt) in [("a", "frontend"), ("r", "review"), ("r", "next")] {
            crate::workspace::record_worker_conversation_dispatch_tx(
                &db, "r", assignment, attempt, "now",
            )
            .unwrap();
        }
        let request = Page {
            target: "t".into(),
            cursor: None,
            limit: 10,
        };
        let before = page(&db, "p", &request).unwrap();
        assert!(before.items.iter().all(|row| row
            .worker_dispatch
            .as_ref()
            .unwrap()
            .terminal_status
            .is_none()));
        for (assignment, attempt, cause, class, refusal) in [
            (
                "a",
                "frontend",
                "native_task_interrupted",
                "owner_paused",
                None,
            ),
            (
                "r",
                "review",
                "turn_ended",
                "result_refused",
                Some("review_project_revision_unstable"),
            ),
            (
                "different-assignment",
                "next",
                "native_service_stopped",
                "runtime_restart",
                None,
            ),
        ] {
            let tx = db.unchecked_transaction().unwrap();
            assert!(crate::scheduler::retry::record_attempt_ending_tx(
                &tx,
                "r",
                assignment,
                attempt,
                cause,
                class,
                &json!({"last_refusal": refusal, "stderr_tail": "private diagnostics"}),
            )
            .unwrap());
            assert!(!crate::scheduler::retry::record_attempt_ending_tx(
                &tx,
                "r",
                assignment,
                attempt,
                cause,
                class,
                &json!({}),
            )
            .unwrap());
            tx.commit().unwrap();
        }
        db.execute(
            "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
             VALUES ('r','WORKER_FAILED','runtime',
                 '{\"attempt_id\":\"frontend\",\"assignment_ref\":\"a\",\"failure_class\":\"owner_paused\"}','now')",
            [],
        ).unwrap();
        let after = page(&db, "p", &request).unwrap();
        let frontend = after.items[0].worker_dispatch.as_ref().unwrap();
        assert_eq!(frontend.terminal_status.as_deref(), Some("interrupted"));
        assert_eq!(
            frontend.terminal_reason.as_deref(),
            Some("native_task_interrupted")
        );
        let review = after.items[1].worker_dispatch.as_ref().unwrap();
        assert_eq!(review.terminal_status.as_deref(), Some("failed"));
        assert_eq!(
            review.terminal_reason.as_deref(),
            Some("review_project_revision_unstable")
        );
        assert!(after.items[2]
            .worker_dispatch
            .as_ref()
            .unwrap()
            .terminal_status
            .is_none());
        let tail = page(
            &db,
            "p",
            &Page {
                cursor: before.tail_cursor,
                ..request
            },
        )
        .unwrap();
        assert_eq!(tail.items.len(), 3);
        for (row, prior) in tail.items.iter().zip([frontend, review]) {
            let update = row.worker_dispatch.as_ref().unwrap();
            assert!(update.update_only);
            assert_eq!(update.attempt_id, prior.attempt_id);
            assert_eq!(update.terminal_status, prior.terminal_status);
            assert_eq!(update.terminal_reason, prior.terminal_reason);
        }
        assert!(!serde_json::to_string(&after.items)
            .unwrap()
            .contains("private diagnostics"));
    }

    #[test]
    fn worker_dispatches_share_the_native_history_cursor_and_keep_attempt_identity() {
        let db = retained(0);
        db.execute_batch(crate::store::schema::READ_INDEXES)
            .unwrap();
        let plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {DISPATCH_ROUTE_SQL}"))
            .unwrap()
            .query_map(("r", "attempt-a", "worker-a"), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("trusted_channels_by_worker_attempt")),
            "{plan:?}"
        );
        assert!(
            plan.iter()
                .any(|line| line.contains("runtime_events_configured_channel")),
            "{plan:?}"
        );
        db.execute_batch("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at) VALUES
          ('ca','hash','r','p','worker','worker-a','attempt-a',1,'now'),
          ('cb','hash','r','p','worker','worker-b','attempt-b',1,'now'),
          ('wrong','hash','r','p','worker','worker-a','attempt-b',1,'now');
          INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
          ('r','NATIVE_SESSION_CONFIGURED','runtime',json_object('channel_id','ca','engine','codex-acp','model','first','model_label','First','parameters',json_object('effort','low')),'now'),
          ('r','NATIVE_SESSION_CONFIGURED','runtime',json_object('channel_id','cb','engine','claude-agent-acp','model','second','parameters',json_object('thought_level','high')),'now'),
          ('r','NATIVE_SESSION_CONFIGURED','runtime',json_object('channel_id','wrong','engine','codex-acp','model','wrong','parameters',json_object('effort','max')),'now');").unwrap();
        assert!(dispatch_route(&db, "r", "worker-a", "missing-attempt")
            .unwrap()
            .is_none());
        db.execute_batch("DELETE FROM host_updates;
          INSERT INTO acp_host_sessions VALUES ('s','/p','r','{\"name\":\"cortex-native\"}','{}','[]','now',NULL);
          INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
          VALUES ('s',0,'user_message','Please proceed',NULL,'2026-12-03T08:13:59Z');").unwrap();
        crate::workspace::record_worker_conversation_dispatch_tx(
            &db,
            "r",
            "worker-a",
            "attempt-a",
            "2026-12-03T08:14:00Z",
        )
        .unwrap();
        let first = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 10,
            },
        )
        .unwrap();
        crate::workspace::record_worker_conversation_dispatch_tx(
            &db,
            "r",
            "worker-b",
            "attempt-b",
            "2026-12-03T08:14:01Z",
        )
        .unwrap();
        let tail = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: first.tail_cursor,
                limit: 10,
            },
        )
        .unwrap();
        let latest = earlier(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 1,
            },
        )
        .unwrap();
        let previous = earlier(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: latest.prev_cursor,
                limit: 1,
            },
        )
        .unwrap();
        let a = serde_json::to_value(&first.items[1]).unwrap();
        let b = serde_json::to_value(&tail.items[0]).unwrap();
        assert_eq!(a, serde_json::to_value(&previous.items[0]).unwrap());
        assert_eq!(b, serde_json::to_value(&latest.items[0]).unwrap());
        assert_eq!(
            a["workerDispatch"],
            json!({"workerId":"worker-a","attemptId":"attempt-a","route":{"engine":"codex-acp","model":"first","effort":"low","modelLabel":"First"}})
        );
        assert_eq!(
            b["workerDispatch"],
            json!({"workerId":"worker-b","attemptId":"attempt-b","route":{"engine":"claude-agent-acp","model":"second","effort":"high"}})
        );
        assert_eq!(a["recordedAt"], "2026-12-03T08:14:00Z");
        assert_eq!(b["recordedAt"], "2026-12-03T08:14:01Z");
        assert_eq!(a["sequence"], "2");
        assert_eq!(b["sequence"], "3");
        assert!(a["text"].is_null());
        assert_eq!(a["availability"], "available");
        // A legacy inspection open does not install indexes or guess a route. The dispatch remains readable.
        db.execute("DROP INDEX runtime_events_configured_channel", [])
            .unwrap();
        let legacy = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 10,
            },
        )
        .unwrap();
        let old = serde_json::to_value(&legacy.items[1]).unwrap();
        assert_eq!(
            old["workerDispatch"],
            json!({"workerId":"worker-a","attemptId":"attempt-a"})
        );
        db.execute_batch(crate::store::schema::READ_INDEXES)
            .unwrap();
        let run = "verification-native";
        for index in 0..2 {
            crate::lifecycle::event_tx(
                &db, "r", "NATIVE_COMMAND_STARTED",
                json!({"ref":format!("cmd-{index}"),"verificationRun":run,"verificationIndex":index}),
            ).unwrap();
        }
        crate::lifecycle::event_tx(
            &db,
            "r",
            "NATIVE_COMMAND_STARTED",
            json!({"ref":"worker-command","verificationRun":"other","channel_id":"worker-channel"}),
        )
        .unwrap();
        let next = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: tail.tail_cursor,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].verification_start.as_deref(), Some(run));
        assert!(next.items[0].text.is_none());
        let recorded_at: String = db
            .query_row(
                "SELECT created_at FROM runtime_events
            WHERE type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.verificationRun')=?
            ORDER BY id LIMIT 1",
                [run],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(next.items[0].recorded_at, recorded_at);
    }

    /// The store's own schema, with one session `s` of task `t` holding `calls` tool calls of
    /// three updates each, one call of 150 updates, and one malformed update.
    fn retained(calls: usize) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::store::schema::SQL).unwrap();
        // Only the history tables matter here; their referenced task and session rows do not.
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute_batch(
            "INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at) VALUES ('t','p','d',1,'e','now');
             INSERT INTO workspace_executions(execution_id,task_id,runtime_task_id,acp_session_id,owner_epoch,bound_at) VALUES ('e','t','r','s',1,'now');",
        )
        .unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let mut seq = 0i64;
        let mut add = |update: String| {
            tx.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                rusqlite::params![seq, update],
            )
            .unwrap();
            seq += 1;
        };
        add("not json".into());
        for n in 0..150 {
            add(json!({"sessionUpdate":if n == 0 {"tool_call"} else {"tool_call_update"},"toolCallId":"long","title":"Run tests","kind":"execute","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":format!("line {n}")}}]}).to_string());
        }
        for i in 0..calls {
            for (n, status) in ["pending", "in_progress", "completed"]
                .into_iter()
                .enumerate()
            {
                add(json!({"sessionUpdate":if n == 0 {"tool_call"} else {"tool_call_update"},"toolCallId":format!("c{i}"),"title":"Read a.ts","kind":"read","status":status,"rawInput":{"path":format!("a{i}.ts")}}).to_string());
            }
        }
        drop(add);
        tx.commit().unwrap();
        db
    }

    #[test]
    fn history_heads_seek_only_bound_sessions_and_match_the_history_page() {
        let db = retained(100);
        db.execute_batch(
            "INSERT INTO acp_host_sessions VALUES ('s','/fixture','r','{}','{}','[]','now',NULL);
             INSERT INTO workspace_executions VALUES ('older','t','previous','different',1,1,'now');
             INSERT INTO host_updates VALUES ('different',900,'{}','now');",
        )
        .unwrap();
        let read = || heads(&db, "p", "/fixture", &["t", "missing"]).unwrap();
        let expected = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: None,
                limit: 20,
            },
        )
        .unwrap();
        assert_eq!(
            read(),
            [workspace_protocol::read::HistoryHead {
                task_id: "t".into(),
                execution_id: "e".into(),
                position: expected.high_watermark,
                questions_empty: true,
            }]
        );
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,created_at) VALUES ('q','r','q','private','now')", []).unwrap();
        assert!(!read()[0].questions_empty);
        assert!(heads(&db, "other", "/fixture", &["t"]).unwrap().is_empty());
        assert!(heads(&db, "p", "/other", &["t"]).unwrap().is_empty());
        assert!(heads(&db, "p", "/fixture", &["t"; 65]).unwrap().is_empty());

        let mut plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {HEADS_SQL}"))
            .unwrap();
        let details = plan
            .query_map(("[\"t\"]", "p", "/fixture"), |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for table in ["host_transcript", "host_updates", "q", "t", "e", "s"] {
            assert!(
                details
                    .iter()
                    .any(|detail| detail.starts_with(&format!("SEARCH {table} "))),
                "{table}: {details:?}"
            );
        }
        assert!(
            details
                .iter()
                .filter(|detail| detail.starts_with("SCAN "))
                .all(|detail| detail.starts_with("SCAN ids ")),
            "{details:?}"
        );
        let (small, _) = steps(&db, read);
        db.execute_batch(
            "WITH RECURSIVE rows(seq) AS (
            SELECT 1000 UNION ALL SELECT seq+1 FROM rows WHERE seq<11000)
            INSERT INTO host_updates SELECT 's',seq,'{}','now' FROM rows",
        )
        .unwrap();
        let (large, heads) = steps(&db, read);
        assert_eq!(heads[0].position.get(), 11001);
        assert!(
            large <= small + 30,
            "history growth increased seek cost: {small} → {large}"
        );
    }

    /// Every tool row merges its call's earlier updates. Through the session index alone that
    /// lookup walked every earlier update of the session, so one late page of a long task took
    /// seconds and a whole conversation read grew with its length squared, holding the
    /// project's one read connection meanwhile. Both lookups must be served by the call index.
    #[test]
    fn a_rows_call_updates_are_read_through_the_call_index() {
        let db = retained(10);
        for first in [false, true] {
            let sql = journal::call_updates_sql(&db, first).unwrap();
            let plan = db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params!["s", 1000, "c3"], |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                plan.iter().any(|step| step.contains(
                    "USING INDEX host_updates_by_call (session_id=? AND <expr>=? AND seq<?)"
                )),
                "{sql}: {plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
        }
    }

    /// The index changes how the rows are found, never which: a malformed update is still
    /// retained (the partial index never evaluates it) and every page reads as before.
    #[test]
    fn the_call_index_leaves_every_page_unchanged() {
        let indexed = retained(400);
        let plain = retained(400);
        plain
            .execute_batch("DROP INDEX host_updates_by_call")
            .unwrap();
        for limit in [100, 7] {
            let a = texts(&indexed, limit);
            assert_eq!(a, texts(&plain, limit));
            assert!(a.iter().any(|t| t.contains("\"callId\":\"long\"")), "{a:?}");
        }
    }
    fn texts(db: &Connection, limit: u16) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let p = page(
                db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor,
                    limit,
                },
            )
            .unwrap();
            out.extend(
                p.items
                    .into_iter()
                    .map(|r| format!("{}|{}", r.kind, r.text.unwrap_or_default())),
            );
            cursor = p.next_cursor;
            if cursor.is_none() {
                return out;
            }
        }
    }

    #[test]
    fn a_completed_compaction_reads_as_one_divider_row() {
        let db = fixture();
        db.execute(
            "INSERT INTO host_transcript VALUES ('s',0,'agent_message','Before.',NULL,'now')",
            [],
        )
        .unwrap();
        for (seq, update) in [
            (
                1,
                json!({"sessionUpdate":"compaction_update","toolCallId":"xa_c:compaction:k","status":"completed"}),
            ),
            (
                2,
                json!({"sessionUpdate":"compaction_update","toolCallId":"xa_c:compaction:k","status":"in_progress"}),
            ),
        ] {
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                rusqlite::params![seq, update.to_string()],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO host_transcript VALUES ('s',3,'agent_message','After.',NULL,'now')",
            [],
        )
        .unwrap();
        assert_eq!(
            texts(&db, 100),
            [
                "assistant|Before.".to_owned(),
                format!("system|{COMPACTION_DIVIDER}"),
                "assistant|After.".to_owned(),
            ]
        );
    }

    /// A retained live store: the coordinator's last chunk ("ARCHITECTURE.md`.")
    /// was followed directly by a worker's first chunk ("I") and the two read as
    /// "…ARCHITECTURE.md.I'll start…".
    #[test]
    fn a_new_message_starts_a_new_paragraph_and_a_streamed_one_stays_whole() {
        let db = fixture();
        for (seq, kind, text, id) in [
            (0, "user_message", "Index it", None),
            (1, "agent_message", "Индексирую `ARCH", Some("xa_c:msg_1")),
            (2, "agent_message", "ITECTURE.md`.", Some("xa_c:msg_1")),
            (3, "agent_message", "I", Some("xa_w:msg_2")),
            (4, "agent_message", "'ll start.", Some("xa_w:msg_2")),
            (6, "agent_message", "After a tool.", Some("xa_w:msg_3")),
            (7, "user_message", "Next", None),
            (8, "agent_message", "Unidentified", None),
            (9, "agent_message", " chunk.", None),
        ] {
            db.execute(
                "INSERT INTO host_transcript VALUES ('s',?,?,?,?,'now')",
                rusqlite::params![seq, kind, text, id],
            )
            .unwrap();
        }
        db.execute("INSERT INTO host_updates VALUES ('s',5,?,'now')", [json!({"sessionUpdate":"tool_call","toolCallId":"c","title":"Read a.ts","kind":"read","rawInput":{"path":"a.ts"}}).to_string()]).unwrap();
        let expected = [
            "user|Index it",
            "assistant|Индексирую `ARCH",
            "assistant|ITECTURE.md`.",
            "user|Next",
            "assistant|Unidentified",
            "assistant| chunk.",
        ];
        let all = texts(&db, 100);
        assert_eq!(
            all.iter()
                .filter(|t| !t.starts_with("tool|"))
                .cloned()
                .collect::<Vec<_>>(),
            expected
        );
        // A page boundary between the two messages keeps the break.
        assert_eq!(
            texts(&db, 3)
                .iter()
                .filter(|t| !t.starts_with("tool|"))
                .cloned()
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// A worker's narration is left out of the task history. A history written before attempts were recorded (no delegation table, or an attempt the task never recorded) keeps
    /// every message as the coordinator's. Attempts are looked up under the runtime task (`r`), which differs from the
    /// workspace task the page is read for (`t`): an attempt filed under the workspace identity names no worker of this run.
    #[test]
    fn a_message_is_a_workers_only_when_its_attempt_is_a_recorded_non_orchestrator_role() {
        let db = fixture();
        for (seq, id) in [
            (0, Some("xa_w:m")),
            (1, Some("xa_unknown:m")),
            (2, Some("synthesis:s:2")),
            (3, None),
            (4, Some("xa_t:m")),
            (5, Some("xa_c:m")),
        ] {
            db.execute(
                "INSERT INTO host_transcript VALUES ('s',?,'agent_message','t',?,'now')",
                rusqlite::params![seq, id],
            )
            .unwrap();
        }
        let kinds = |db: &Connection| {
            texts(db, 100)
                .into_iter()
                .map(|t| t.split('|').next().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds(&db), ["assistant"; 5]);
        db.execute_batch("DROP TABLE delegation_provisioning")
            .unwrap();
        assert_eq!(kinds(&db), ["assistant"; 6]);
    }

    /// Conversation shows only the coordinator: tool calls of a worker attempt are left out, the coordinator's stay.
    #[test]
    fn conversation_omits_worker_tool_calls_and_keeps_the_coordinators() {
        let db = fixture();
        for (seq, call) in [
            (0, "xa_c:one"),
            (1, "xa_w:two"),
            (2, "xa_c:three"),
            (3, "xa_w:four"),
        ] {
            let update = json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"Read a.ts","kind":"read","rawInput":{"path":"a.ts"}});
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                rusqlite::params![seq, update.to_string()],
            )
            .unwrap();
        }
        let calls = texts(&db, 2)
            .iter()
            .filter_map(|t| {
                t.strip_prefix("tool|Workspace step: ").map(|s| {
                    serde_json::from_str::<Value>(s).unwrap()["callId"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(calls, ["xa_c:one", "xa_c:three"]);
    }

    /// On the store's own schema, where the workspace task (`t`) and the runtime task its attempts are recorded under (`r`)
    /// differ, a worker's narration and tool calls written into the coordinator's session are left out; the coordinator's stay.
    #[test]
    fn on_the_store_schema_a_workers_rows_are_found_by_the_runtime_task() {
        let db = retained(0);
        db.execute_batch(
            "DELETE FROM host_updates;
             INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at) VALUES
               ('k1','r','xa_c','orchestrator','ready','ready',1,'0','0'),('k2','r','xa_w','worker-devops-engineer','ready','ready',1,'0','0');
             INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES
               ('s',0,'agent_message','coordinator','xa_c:m1','now'),('s',1,'agent_message','worker','xa_w:m2','now');",
        )
        .unwrap();
        for (seq, call) in [(2, "xa_c:one"), (3, "xa_w:two")] {
            let update = json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"Run","kind":"execute","status":"in_progress","rawInput":{"command":"ls"}});
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                rusqlite::params![seq, update.to_string()],
            )
            .unwrap();
        }
        let all = texts(&db, 100);
        assert!(all.iter().any(|t| t == "assistant|coordinator"), "{all:?}");
        assert!(
            !all.iter()
                .any(|t| t.contains("worker") || t.contains("xa_w")),
            "{all:?}"
        );
        assert!(all.iter().any(|t| t.contains("xa_c:one")), "{all:?}");
    }

    #[test]
    fn a_refused_calls_retained_reason_reads_on_its_step() {
        let db = fixture();
        for (seq, update) in [
            json!({"sessionUpdate":"tool_call","toolCallId":"plan","title":"orchestrator: mcp__cortex__plan_submit","kind":"other","status":"pending"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"plan","status":"failed","failure":"No plan was recorded (plan_invalid)."}),
            json!({"sessionUpdate":"tool_call","toolCallId":"draft","title":"worker-x: mcp__cortex__draft_write","kind":"edit","status":"pending"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"draft","status":"failed","failure":"PRIVATE"}),
        ]
        .into_iter()
        .enumerate()
        {
            db.execute("INSERT INTO host_updates VALUES ('s',?,?,'now')", rusqlite::params![seq as i64, update.to_string()]).unwrap();
        }
        let steps: Vec<Value> = texts(&db, 100)
            .iter()
            .filter_map(|t| {
                t.strip_prefix("tool|Workspace step: ")
                    .map(|s| serde_json::from_str(s).unwrap())
            })
            .collect();
        let last = |id: &str| {
            steps
                .iter()
                .rev()
                .find(|s| s["callId"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(
            last("plan")["failure"],
            "No plan was recorded (plan_invalid)."
        );
        assert_eq!(last("plan")["status"], "failed");
        assert_eq!(
            last("draft")["failure"],
            "PRIVATE",
            "a refusal reason shows for every call"
        );
    }

    /// The store's schema with an empty session `s` of task `t` (runtime task `r`), whose coordinator attempt is `xa_c`
    /// and whose worker attempt is `xa_w`.
    fn session() -> Connection {
        let db = retained(0);
        db.execute_batch(crate::store::schema::READ_INDEXES)
            .unwrap();
        db.execute_batch(
            "DELETE FROM host_updates;
             INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at) VALUES
               ('k1','r','xa_c','orchestrator','ready','ready',1,'0','0'),('k2','r','xa_w','worker-devops-engineer','ready','ready',1,'0','0');",
        )
        .unwrap();
        db
    }
    fn at(seq: i64) -> String {
        format!("2026-11-17T10:00:00.{seq:06}+00:00")
    }
    /// One coordinator (or, with attempt `xa_w`, worker) chunk at `seq` of message `message`.
    fn say(db: &Connection, seq: i64, attempt: &str, message: i64, text: &str) {
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES ('s',?,'agent_message',?,?,?)",
            rusqlite::params![seq, text, format!("{attempt}:m{message}"), at(seq)]).unwrap();
    }
    fn step(db: &Connection, seq: i64, call: &str, status: &str) {
        let update = json!({"sessionUpdate":"tool_call_update","toolCallId":call,"title":"Read a.ts","kind":"read","status":status,"rawInput":{"path":"a.ts"}});
        db.execute(
            "INSERT INTO host_updates VALUES ('s',?,?,?)",
            rusqlite::params![seq, update.to_string(), at(seq)],
        )
        .unwrap();
    }
    /// `n` coordinator rows from `from` on: chunks of a message every ten rows, with a tool update every third row.
    fn grow(db: &Connection, from: i64, n: i64) {
        let tx = db.unchecked_transaction().unwrap();
        for seq in from..from + n {
            if seq % 3 == 2 {
                step(
                    &tx,
                    seq,
                    &format!("xa_c:call{}", seq / 30),
                    if seq % 2 == 0 {
                        "in_progress"
                    } else {
                        "completed"
                    },
                )
            } else {
                say(&tx, seq, "xa_c", seq / 10, &format!("part {seq} "))
            }
        }
        tx.commit().unwrap();
    }
    /// Pages from `cursor` until none is left: the rows in order and the forward cursor of the last page.
    fn follow(
        db: &Connection,
        limit: u16,
        mut cursor: Option<String>,
    ) -> CoreResult<(Vec<HistoryRow>, String)> {
        let mut rows = Vec::new();
        loop {
            let p = page(
                db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor,
                    limit,
                },
            )?;
            assert!(p.items.len() <= limit as usize);
            rows.extend(p.items);
            cursor = p.next_cursor;
            if cursor.is_none() {
                return Ok((
                    rows,
                    p.tail_cursor
                        .expect("a history page names its forward cursor"),
                ));
            }
        }
    }
    fn ids(rows: &[HistoryRow]) -> Vec<String> {
        rows.iter().map(|r| r.history_id.clone()).collect()
    }
    fn said(rows: &[HistoryRow]) -> Vec<String> {
        rows.iter()
            .filter(|r| r.kind == "assistant")
            .map(|r| r.text.clone().unwrap_or_default())
            .collect()
    }

    /// A forward read returns exactly the rows written after the position it continues from, in order and paged, and a
    /// first read followed by forward reads holds what one whole read holds: nothing twice, nothing missing.
    #[test]
    fn a_forward_read_returns_exactly_the_rows_after_its_position() {
        let db = session();
        grow(&db, 0, 30);
        let (first, tail) = follow(&db, 7, None).unwrap();
        // Nothing new: an empty page that stays where it was.
        let (none, same) = follow(&db, 7, Some(tail.clone())).unwrap();
        assert!(none.is_empty());
        assert_eq!(same, tail);
        grow(&db, 30, 25);
        let (more, tail) = follow(&db, 7, Some(tail)).unwrap();
        assert!(
            more.iter().all(|r| r.sequence.get() > 30),
            "{:?}",
            ids(&more)
        );
        let (whole, whole_tail) = follow(&db, 7, None).unwrap();
        assert_eq!([ids(&first), ids(&more)].concat(), ids(&whole));
        assert_eq!(tail, whole_tail);
        // A row's later update reads as its own row of the same call, so the client merges it into the step on screen.
        assert!(more.iter().any(|r| r.kind == "tool"));
    }

    /// Every statement a forward read runs seeks the session's position through an index: no scan of the session, no
    /// sort of it.
    #[test]
    fn a_forward_reads_statements_seek_through_the_session_indexes() {
        let db = session();
        grow(&db, 0, 50);
        for sql in [FORWARD_SQL, ANCHOR_SQL, MAXIMUM_SQL] {
            let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let count = statement.parameter_count();
            let values: Vec<rusqlite::types::Value> = (0..count)
                .map(|i| {
                    if i == 0 {
                        "s".to_owned().into()
                    } else {
                        10i64.into()
                    }
                })
                .collect();
            let plan = statement
                .query_map(rusqlite::params_from_iter(values), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                ["host_updates", "host_transcript"].iter().all(|table| plan
                    .iter()
                    .any(|s| s.starts_with(&format!("SEARCH {table}"))
                        && s.contains("INDEX")
                        && s.contains("session_id=?"))),
                "{sql}: {plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|s| s.starts_with("SCAN host_") || s.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
        }
    }

    /// SQLite virtual-machine steps spent by `read`, counted by a progress callback on every step.
    fn steps<T>(db: &Connection, read: impl FnOnce() -> T) -> (u64, T) {
        use std::sync::atomic::{AtomicU64, Ordering};
        extern "C" fn tick(counter: *mut std::ffi::c_void) -> std::ffi::c_int {
            // SAFETY: the pointer is the `AtomicU64` below, alive until the callback is removed.
            unsafe { &*(counter as *const AtomicU64) }.fetch_add(1, Ordering::Relaxed);
            0
        }
        let counter = AtomicU64::new(0);
        // SAFETY: the handle belongs to `db`, used on this thread only; the callback is removed before `counter` drops.
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(
                db.handle(),
                1,
                Some(tick),
                &counter as *const _ as *mut _,
            )
        };
        let value = read();
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(db.handle(), 0, None, std::ptr::null_mut())
        };
        (counter.load(Ordering::Relaxed), value)
    }

    #[test]
    fn history_stops_the_merge_when_a_page_fills_its_byte_budget() {
        let db = session();
        let body = "x".repeat(32_000);
        say(&db, 0, "xa_c", 0, &body);
        say(&db, 1, "xa_c", 1, &body);
        grow(&db, 2, 500);
        say(&db, 502, "xa_c", 502, &body);
        say(&db, 503, "xa_c", 503, &body);
        for backwards in [false, true] {
            let read = |limit| {
                steps(&db, || {
                    let request = Page {
                        target: "t".into(),
                        cursor: None,
                        limit,
                    };
                    if backwards {
                        earlier(&db, "p", &request).unwrap()
                    } else {
                        page(&db, "p", &request).unwrap()
                    }
                })
            };
            let (small, first) = read(2);
            let (large, second) = read(200);
            assert_eq!(first.items.len(), 1);
            assert_eq!(ids(&first.items), ids(&second.items));
            assert!(second.prev_cursor.is_some() || second.next_cursor.is_some());
            assert!(
                large <= small + 100,
                "backwards={backwards}, steps={small}/{large}"
            );
        }
    }

    /// A forward read of the same ten new rows costs the same on a conversation of 200 rows as on one of 10,000: its work
    /// does not grow with the history before its position.
    #[test]
    fn a_forward_reads_cost_does_not_grow_with_the_history_before_it() {
        let mut cost = Vec::new();
        for n in [200, 10_000] {
            let db = session();
            grow(&db, 0, n);
            let (_, tail) = follow(&db, 100, None).unwrap();
            grow(&db, n, 10);
            let started = std::time::Instant::now();
            let (vm, read) = steps(&db, || follow(&db, 100, Some(tail.clone())).unwrap());
            eprintln!(
                "forward_read rows={n} new_rows={} vm_steps={vm} micros={}",
                read.0.len(),
                started.elapsed().as_micros()
            );
            assert_eq!(read.0.len(), 10);
            cost.push(vm);
        }
        // Deeper index pages cost a few more steps per seek; nothing proportional to the 50 times longer prefix.
        assert!(cost[1] <= cost[0] + cost[0] / 4, "{cost:?}");
    }

    /// A compact page leaves a tool step's input, output and edit text out, keeps what its collapsed row reads, and
    /// `history.step` reads the same row whole.
    #[test]
    fn a_compact_page_leaves_tool_output_out_and_a_step_read_returns_it_whole() {
        let db = session();
        let big = "x".repeat(5000);
        let updates = [
            json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"mcp__cortex__read_report","kind":"other","status":"pending","rawInput":{"report_id":"rep_1","padding":big}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","content":[{"type":"content","content":{"type":"text","text":big}}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"c3","title":"Run","kind":"execute","status":"completed","rawInput":{"command":"ls"}}),
        ];
        for (seq, update) in updates.iter().enumerate() {
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,'now')",
                rusqlite::params![seq as i64, update.to_string()],
            )
            .unwrap();
        }
        let request = Page {
            target: "t".into(),
            cursor: None,
            limit: 10,
        };
        let full = page(&db, "p", &request).unwrap();
        let compact = page_with(&db, "p", &request, true).unwrap();
        assert_eq!(full.items.len(), 3);
        assert_eq!(full.items.len(), compact.items.len());
        let step = |row: &HistoryRow| -> Value {
            serde_json::from_str(
                row.text
                    .as_deref()
                    .unwrap()
                    .strip_prefix(STEP_PREFIX)
                    .unwrap(),
            )
            .unwrap()
        };
        let report = step(&compact.items[1]);
        assert_eq!(report["lazy"], true);
        assert_eq!(report["rowSeq"], 2);
        assert!(report.get("output").is_none());
        let stub: Value = serde_json::from_str(report["input"].as_str().unwrap()).unwrap();
        assert_eq!(stub, json!({"report_id":"rep_1"}));
        assert!(full.items[1].text.as_ref().unwrap().len() > 10_000);
        assert!(compact.items[1].text.as_ref().unwrap().len() < 600);
        // A small step and the rest of each row are unchanged.
        assert_eq!(compact.items[2].text, full.items[2].text);
        assert_eq!(compact.items[1].tool_status, full.items[1].tool_status);
        // The row read whole is the full page's row.
        let whole = super::step(
            &db,
            "p",
            &workspace_protocol::core::StepTarget {
                target: "t".into(),
                sequence: compact.items[1].sequence,
            },
        )
        .unwrap();
        assert_eq!(whole.items.len(), 1);
        assert_eq!(whole.items[0].text, full.items[1].text);
        assert!(super::step(
            &db,
            "p",
            &workspace_protocol::core::StepTarget {
                target: "t".into(),
                sequence: ver(99).unwrap()
            }
        )
        .is_err());
    }
    #[test]
    fn compact_edit_steps_carry_their_changed_line_counts() {
        let text = format!(
            "{STEP_PREFIX}{}",
            json!({"title":"Edit","callId":"c","kind":"edit","path":"a.ts","oldText":"a\nb\nc\n".repeat(200),"newText":"a\nB\nc\nd\n".repeat(200)})
        );
        let compact: Value =
            serde_json::from_str(compact_step(text, 7).strip_prefix(STEP_PREFIX).unwrap()).unwrap();
        assert!(compact.get("oldText").is_none() && compact.get("newText").is_none());
        assert_eq!(compact["lazy"], true);
        assert!(compact["editAdd"].as_u64().unwrap() > 0);
        assert_eq!(edit_counts("a\nb\nc\n", "a\nB\nc\nd\n"), Some((3, 2)));
        assert_eq!(edit_counts("same\n", "same\n"), None);
    }
    /// A worker's rows in the coordinator's session are left out of a forward read, and its position still moves past
    /// them: the next read starts after them, not at them.
    #[test]
    fn a_forward_read_moves_past_a_workers_rows() {
        let db = session();
        grow(&db, 0, 10);
        let (_, tail) = follow(&db, 100, None).unwrap();
        for seq in 10..160 {
            say(&db, seq, "xa_w", 1, "worker");
        }
        let (rows, tail) = follow(&db, 100, Some(tail)).unwrap();
        assert!(rows.is_empty());
        assert_eq!(tail.split('.').nth(2), Some("159"));
        say(&db, 160, "xa_c", 99, "coordinator");
        let (vm, (rows, _)) = steps(&db, || follow(&db, 100, Some(tail)).unwrap());
        assert_eq!(said(&rows), ["\n\ncoordinator"]);
        eprintln!("forward_after_worker_rows vm_steps={vm}");
        // Only the one new row is read, never the 150 worker rows behind it again.
        assert!(vm < 2_000, "{vm}");
    }

    /// A history whose rows are gone, or were written again under the same positions, is refused as reset, and a cursor of
    /// another session, page size or project is refused as invalid: the reader reads the whole history again.
    #[test]
    fn a_forward_read_of_a_history_that_changed_underneath_is_refused() {
        let code = |db: &Connection, cursor: &str| {
            page(
                db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor: Some(cursor.into()),
                    limit: 100,
                },
            )
            .unwrap_err()
            .code()
        };
        let db = session();
        grow(&db, 0, 20);
        let (_, tail) = follow(&db, 100, None).unwrap();
        db.execute_batch(
            "DELETE FROM host_transcript WHERE seq>=15; DELETE FROM host_updates WHERE seq>=15;",
        )
        .unwrap();
        assert_eq!(code(&db, &tail), "history_reset");
        grow(&db, 15, 5);
        db.execute(
            "UPDATE host_transcript SET created_at='2026-11-18T00:00:00.000000+00:00' WHERE seq=19",
            [],
        )
        .unwrap();
        assert_eq!(code(&db, &tail), "history_reset");
        let other = tail.replacen("nt1.", "nt1.0", 1);
        assert_eq!(code(&db, &other), "invalid_cursor");
        let (_, tail) = follow(&db, 100, None).unwrap();
        assert!(follow(&db, 100, Some(tail.clone())).is_ok());
        db.execute(
            "UPDATE workspace_executions SET acp_session_id='replacement'",
            [],
        )
        .unwrap();
        assert_eq!(code(&db, &tail), "invalid_cursor");
    }

    /// One backward page from `cursor` (none: the newest rows).
    fn back_page(
        db: &Connection,
        limit: u16,
        cursor: Option<String>,
    ) -> CoreResult<ReadPage<HistoryRow>> {
        earlier(
            db,
            "p",
            &Page {
                target: "t".into(),
                cursor,
                limit,
            },
        )
    }
    /// The whole history read backwards: each page as returned (oldest page first) and the first page's forward cursor.
    fn backwards(db: &Connection, limit: u16) -> (Vec<Vec<HistoryRow>>, String) {
        let first = back_page(db, limit, None).unwrap();
        let tail = first
            .tail_cursor
            .clone()
            .expect("the newest page names its forward cursor");
        let mut pages = Vec::new();
        let mut page = first;
        loop {
            assert!(page.items.len() <= limit as usize);
            assert!(page.next_cursor.is_none());
            let prev = page.prev_cursor.clone();
            pages.insert(0, page.items);
            let Some(cursor) = prev else {
                return (pages, tail);
            };
            page = back_page(db, limit, Some(cursor)).unwrap();
            assert!(
                page.tail_cursor.is_some(),
                "every consumed page names its own forward cursor"
            );
        }
    }

    /// Read backwards, the newest rows come first and in source order, each page holds at most `limit` source rows, and
    /// the pages put together (transcript and update rows merged by position, worker rows and hidden updates left out)
    /// hold exactly what one forward read holds; the newest page's forward cursor is the forward read's own.
    #[test]
    fn a_backward_read_puts_together_exactly_the_forward_read() {
        let db = session();
        grow(&db, 0, 230);
        for seq in 230..260 {
            say(&db, seq, "xa_w", 7, "worker");
        }
        grow(&db, 260, 40);
        for limit in [100, 7, 1] {
            let (whole, whole_tail) = follow(&db, limit, None).unwrap();
            let (pages, tail) = backwards(&db, limit);
            for page in &pages {
                assert!(page
                    .windows(2)
                    .all(|w| w[0].sequence.get() < w[1].sequence.get()));
            }
            let joined: Vec<HistoryRow> = pages.concat();
            assert_eq!(ids(&joined), ids(&whole), "limit {limit}");
            let text = |rows: &[HistoryRow]| {
                rows.iter()
                    .map(|r| {
                        format!(
                            "{}|{}|{:?}",
                            r.kind,
                            r.text.clone().unwrap_or_default(),
                            r.tool_status
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(text(&joined), text(&whole), "limit {limit}");
            assert_eq!(tail, whole_tail, "limit {limit}");
            assert!(
                joined.iter().any(|r| r.kind == "tool")
                    && joined.iter().any(|r| r.kind == "assistant")
            );
            assert!(!said(&joined).iter().any(|t| t.contains("worker")));
        }
        // The newest page is the end of the conversation: its last row is the newest display row.
        let newest = back_page(&db, 100, None).unwrap();
        assert_eq!(
            newest.items.last().unwrap().history_id,
            follow(&db, 100, None).unwrap().0.last().unwrap().history_id
        );
        assert!(newest.prev_cursor.is_some());
    }

    /// A long call's merged step, a malformed update and the store's own schema read the same backwards as forwards.
    #[test]
    fn a_backward_read_of_the_retained_store_matches_the_forward_read() {
        let db = retained(120);
        for limit in [100, 9] {
            let (pages, _) = backwards(&db, limit);
            let joined = pages.concat();
            let forward = texts(&db, limit);
            assert_eq!(
                joined
                    .iter()
                    .map(|r| format!("{}|{}", r.kind, r.text.clone().unwrap_or_default()))
                    .collect::<Vec<_>>(),
                forward
            );
        }
    }

    /// After the newest page, later rows arrive through its forward cursor exactly as after a forward read; an empty
    /// conversation reads as one empty page with no earlier rows.
    #[test]
    fn a_backward_reads_forward_cursor_continues_with_the_new_rows() {
        let db = session();
        let empty = back_page(&db, 100, None).unwrap();
        assert!(empty.items.is_empty() && empty.prev_cursor.is_none());
        grow(&db, 0, 120);
        let (_, tail) = backwards(&db, 100);
        grow(&db, 120, 15);
        let (more, _) = follow(&db, 100, Some(tail)).unwrap();
        assert!(!more.is_empty());
        assert!(
            more.iter().all(|r| r.sequence.get() > 120),
            "{:?}",
            ids(&more)
        );
    }

    #[test]
    fn a_historical_page_cursor_restores_the_page_and_continues_forward() {
        let db = session();
        grow(&db, 0, 120);
        let latest = back_page(&db, 10, None).unwrap();
        let historical = back_page(&db, 10, latest.prev_cursor).unwrap();
        let cursor = historical
            .tail_cursor
            .expect("historical page names its end");
        let restored = back_page(&db, 10, Some(cursor.clone())).unwrap();
        assert_eq!(ids(&restored.items), ids(&historical.items));
        assert_eq!(restored.prev_cursor, historical.prev_cursor);
        let (newer, _) = follow(&db, 10, Some(cursor)).unwrap();
        assert_eq!(ids(&newer), ids(&latest.items));
    }

    /// Both cursor directions bind to the page size, task and session. A cursor
    /// whose position was removed or rewritten reports `history_reset`.
    #[test]
    fn a_backward_cursor_is_bound_and_checked() {
        let db = session();
        grow(&db, 0, 60);
        let prev = back_page(&db, 10, None).unwrap().prev_cursor.unwrap();
        let code = |db: &Connection, limit: u16, cursor: &str| {
            back_page(db, limit, Some(cursor.into()))
                .unwrap_err()
                .code()
        };
        assert_eq!(code(&db, 20, &prev), "invalid_cursor");
        assert_eq!(
            code(&db, 10, &prev.replacen("np1.", "np1.0", 1)),
            "invalid_cursor"
        );
        assert_eq!(
            code(&db, 10, &prev.replacen("np1.", "nh2.", 1)),
            "invalid_cursor"
        );
        let (_, tail) = follow(&db, 10, None).unwrap();
        assert_eq!(code(&db, 20, &tail), "invalid_cursor");
        assert!(back_page(&db, 10, Some(tail)).is_ok());
        let forward = page(
            &db,
            "p",
            &Page {
                target: "t".into(),
                cursor: Some(prev.clone()),
                limit: 10,
            },
        )
        .unwrap_err()
        .code();
        assert_eq!(forward, "invalid_cursor");
        let position: i64 = prev.split('.').nth(2).unwrap().parse().unwrap();
        for bad in [
            format!("{}", position + 1000),
            "-1".into(),
            "0".into(),
            format!("0{position}"),
        ] {
            let mut fields: Vec<String> = prev.split('.').map(str::to_owned).collect();
            fields[2] = bad;
            let c = code(&db, 10, &fields.join("."));
            assert!(c == "invalid_cursor" || c == "history_reset", "{c}");
        }
        assert!(back_page(&db, 10, Some(prev.clone())).is_ok());
        db.execute(
            "UPDATE host_transcript SET created_at='2026-11-18T00:00:00.000000+00:00' WHERE seq=?",
            [position],
        )
        .unwrap();
        db.execute(
            "UPDATE host_updates SET created_at='2026-11-18T00:00:00.000000+00:00' WHERE seq=?",
            [position],
        )
        .unwrap();
        assert_eq!(code(&db, 10, &prev), "history_reset");
        let prev = back_page(&db, 10, None).unwrap().prev_cursor.unwrap();
        db.execute_batch(
            "DELETE FROM host_transcript WHERE seq>=40; DELETE FROM host_updates WHERE seq>=40;",
        )
        .unwrap();
        assert_eq!(code(&db, 10, &prev), "history_reset");
        let prev = back_page(&db, 10, None).unwrap().prev_cursor.unwrap();
        db.execute(
            "UPDATE workspace_executions SET acp_session_id='replacement'",
            [],
        )
        .unwrap();
        assert_eq!(code(&db, 10, &prev), "invalid_cursor");
    }

    /// A backward read seeks its position through each table's (session, seq) index, and the newest page of a 10,000-row
    /// conversation costs about what it costs on a 200-row one.
    #[test]
    fn a_backward_read_seeks_and_does_not_grow_with_the_history() {
        let db = session();
        grow(&db, 0, 50);
        {
            let sql = BACKWARD_SQL;
            let plan = db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params!["s", 40, 10], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                ["host_updates", "host_transcript"].iter().all(|table| plan
                    .iter()
                    .any(|s| s.starts_with(&format!("SEARCH {table}"))
                        && s.contains("INDEX")
                        && s.contains("session_id=?"))),
                "{sql}: {plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|s| s.starts_with("SCAN host_") || s.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
        }
        let mut cost = Vec::new();
        for n in [200, 10_000] {
            let db = session();
            grow(&db, 0, n);
            let (vm, page) = steps(&db, || back_page(&db, 100, None).unwrap());
            eprintln!(
                "backward_read rows={n} items={} vm_steps={vm}",
                page.items.len()
            );
            assert!(page.prev_cursor.is_some());
            cost.push(vm);
        }
        assert!(cost[1] <= cost[0] + cost[0] / 4, "{cost:?}");
    }

    fn tail_page(
        db: &Connection,
        limit: u16,
        cursor: Option<String>,
    ) -> CoreResult<ReadPage<HistoryRow>> {
        tail(
            db,
            "p",
            &Page {
                target: "t".into(),
                cursor,
                limit,
            },
            &[],
        )
    }
    /// What a reader that concatenates adjacent text rows of one turn makes of rows: kind, text and status in order.
    fn joined(rows: &[HistoryRow]) -> Vec<String> {
        let mut out: Vec<(String, String, Option<String>)> = Vec::new();
        for row in rows {
            let text = row.text.clone().unwrap_or_default();
            if let Some(last) = out.last_mut() {
                if last.0 == "assistant" && row.kind == "assistant" {
                    last.1.push_str(&text);
                    continue;
                }
            }
            if row.kind == "assistant" && text.trim().is_empty() {
                continue;
            }
            out.push((row.kind.clone(), text, row.tool_status.clone()));
        }
        out.into_iter()
            .map(|(k, t, s)| format!("{k}|{t}|{s:?}"))
            .collect()
    }
    /// A reply stored as hundreds of fragments, with worker rows and tool steps around it, is one short page, and the
    /// pages read backwards hold exactly what the forward read holds once adjacent fragments are joined.
    #[test]
    fn a_tail_read_joins_fragments_and_matches_the_forward_read() {
        let db = session();
        grow(&db, 0, 60);
        for seq in 60..80 {
            say(&db, seq, "xa_w", 7, "worker");
        }
        // Three hundred fragments of one message, with a worker row between two of them.
        for seq in 80..380 {
            say(&db, seq, "xa_c", 99, &format!("f{seq} "));
        }
        say(&db, 380, "xa_w", 8, "worker again");
        grow(&db, 381, 12);
        let (whole, whole_tail) = follow(&db, 100, None).unwrap();
        let expected = joined(&whole);
        for limit in [100u16, 12, 3, 1] {
            let first = tail_page(&db, limit, None).unwrap();
            // The cursor is bound to the page size; its position is the forward read's own.
            assert_eq!(
                first
                    .tail_cursor
                    .as_deref()
                    .unwrap()
                    .split('.')
                    .skip(2)
                    .collect::<Vec<_>>(),
                whole_tail.split('.').skip(2).collect::<Vec<_>>()
            );
            assert!(first.items.len() <= limit as usize, "limit {limit}");
            let mut pages = vec![first.items.clone()];
            let mut prev = first.prev_cursor.clone();
            let mut requests = 1;
            while let Some(cursor) = prev {
                let page = tail_page(&db, limit, Some(cursor)).unwrap();
                assert!(page.tail_cursor.is_some() && page.next_cursor.is_none());
                prev = page.prev_cursor.clone();
                pages.insert(0, page.items);
                requests += 1;
                assert!(requests < 400, "limit {limit}");
            }
            let all: Vec<HistoryRow> = pages.concat();
            assert!(
                all.windows(2)
                    .all(|w| w[0].sequence.get() < w[1].sequence.get()),
                "limit {limit}"
            );
            assert_eq!(joined(&all), expected, "limit {limit}");
            if limit == 100 {
                assert_eq!(requests, 1);
            }
        }
        let page = tail_page(&db, 12, None).unwrap();
        let reply = page
            .items
            .iter()
            .find(|r| r.text.as_deref().is_some_and(|t| t.contains("f80 ")))
            .unwrap();
        assert!(
            reply.through_sequence.is_some() && reply.text.as_deref().unwrap().contains("f379 ")
        );
        assert!(!said(&page.items).iter().any(|t| t.contains("worker")));
        // A cursor read after the page's own forward cursor sees only the rows written after it.
        grow(&db, 393, 6);
        let (later, _) = follow(&db, 12, page.tail_cursor.clone()).unwrap();
        assert!(!later.is_empty() && later.iter().all(|r| r.sequence.get() > 393));
    }
    /// A decision card between two fragments ends the text above it: the fragments stay separate rows there.
    #[test]
    fn a_tail_read_does_not_join_fragments_across_a_decision_card() {
        let db = session();
        for seq in 0..40 {
            say(&db, seq, "xa_c", 1, &format!("f{seq} "));
        }
        let page = |breaks: &[i64]| {
            tail(
                &db,
                "p",
                &Page {
                    target: "t".into(),
                    cursor: None,
                    limit: 100,
                },
                breaks,
            )
            .unwrap()
        };
        assert_eq!(page(&[]).items.len(), 1);
        let split = page(&[20, 21]);
        assert_eq!(split.items.len(), 3);
        assert_eq!(split.items[0].through_sequence.map(|v| v.get()), Some(20));
        assert_eq!(split.items[1].sequence.get(), 21);
        assert!(split.items[1].through_sequence.is_none());
        assert_eq!(split.items[2].sequence.get(), 22);
        assert_eq!(joined(&split.items), joined(&page(&[]).items));
    }
    /// The measured sparse tail: a reply of hundreds of fragments behind a longer run of worker rows is one page.
    #[test]
    fn a_tail_read_of_a_sparse_tail_is_one_request() {
        let db = session();
        grow(&db, 0, 3000);
        let tx = db.unchecked_transaction().unwrap();
        for seq in 3000..3350 {
            say(&tx, seq, "xa_c", 77, &format!("Reply fragment {seq}. "));
        }
        for seq in 3350..4300 {
            say(&tx, seq, "xa_w", 78, "Worker fragment");
        }
        tx.commit().unwrap();
        say(&db, 4300, "xa_c", 79, "Most recent");
        let started = std::time::Instant::now();
        let page = tail_page(&db, 100, None).unwrap();
        eprintln!(
            "sparse_tail items={} source_rows_scanned<=4000 ms={:.1}",
            page.items.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        let reply = page
            .items
            .iter()
            .find(|r| {
                r.text
                    .as_deref()
                    .is_some_and(|t| t.contains("Reply fragment 3000. "))
            })
            .unwrap();
        assert!(reply
            .text
            .as_deref()
            .unwrap()
            .contains("Reply fragment 3349. "));
        assert!(page.items.len() <= 100 && page.prev_cursor.is_some());
    }
    #[test]
    fn a_tail_read_uses_the_indexed_seeks_and_leaves_out_display_updates() {
        let db = session();
        grow(&db, 0, 50);
        {
            let sql = BACKWARD_SQL;
            let plan = db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params!["s", 40, 200], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|s| s.starts_with("SEARCH host_") && s.contains("INDEX")),
                "{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|s| s.starts_with("SCAN host_") || s.contains("TEMP B-TREE")),
                "{plan:?}"
            );
        }
        let row = |text: &str| HistoryRow {
            history_id: "h".into(),
            sequence: ver(1).unwrap(),
            revision: ver(1).unwrap(),
            kind: "system".into(),
            text: Some(text.into()),
            tool_status: None,
            recorded_at: String::new(),
            availability: "available".into(),
            reply_turn: None,
            reply_closed: None,
            question_context_sequence: None,
            through_sequence: None,
            worker_dispatch: None,
            verification_start: None,
            result_snapshot: None,
            reason: None,
        };
        assert!(tail_inert(&row("Display update: tool")));
        assert!(!tail_inert(&row("Display update: Reply closed")));
        assert!(!tail_inert(&row("Context compacted")));
    }

    #[test]
    fn legacy_compatibility_lookups_keep_scalar_limits() {
        assert!(PUBLISHED_EXISTS_SQL.contains("LIMIT 1"));

        // A retained attempt may have many provisioning rows. The boolean
        // projection must remain correct without materializing that history.
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(task_id TEXT, actor TEXT, type TEXT, payload_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT, attempt_id TEXT, role_id TEXT);",
        )
        .unwrap();
        for i in 0..1024 {
            db.execute(
                "INSERT INTO delegation_provisioning VALUES (?1, 'attempt', ?2)",
                rusqlite::params!["task", format!("worker-{i}")],
            )
            .unwrap();
        }
        assert!(legacy_history_available(&db, "task").unwrap() == false);

        db.execute(
            "INSERT INTO runtime_events VALUES ('task','runtime','TASK_STATE_CHANGED',
             '{\"state\":\"COMPLETED\"}')",
            [],
        )
        .unwrap();
        assert!(legacy_history_available(&db, "task").unwrap() == true);
    }
}

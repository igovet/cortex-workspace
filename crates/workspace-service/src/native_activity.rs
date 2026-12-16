//! Display-only native ACP activity. Never tool authority or engine context.
use cortex_core::{
    channels::Credential,
    store::{
        executor::{FileDisplay, LiveTarget, StoreExecutor},
        journal,
    },
    CoreError, CoreResult,
};
use cortex_engine::gateway::{invalid_field_message, VALIDATION_HINT};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

fn clipped(s: &str, limit: usize) -> String {
    let mut chars = s.chars();
    let mut text: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        text.push_str("\n[Content clipped]");
    }
    text
}
/// Credential-redacted and bounded: a selected input is display text, never authority.
fn redacted(s: &str, limit: usize) -> String {
    crate::machine::redact_display_text(&clipped(s, limit))
}
const PATHS: [&str; 4] = ["file_path", "filePath", "path", "absolutePath"];
const REFS: [&str; 5] = ["report_id", "report_ref", "draft_id", "source_ref", "skill"];
const KINDS: [&str; 10] = [
    "read",
    "edit",
    "delete",
    "move",
    "search",
    "execute",
    "think",
    "fetch",
    "switch_mode",
    "other",
];
/// Longest text kept for one argument or one result; longer text ends in a clip marker.
const TEXT_LIMIT: usize = 16_000;
/// Argument names whose values are credentials (whole words, see `secret_name`): their values never reach display history.
fn secret_key(key: &str) -> bool {
    crate::machine::secret_name(key)
}
/// One argument value as the engine sent it: bounded in depth, width and text, with
/// credential-looking text and the value of a credential-named key redacted. Nothing
/// else is dropped, so a row shows the call's real input.
fn value(v: &Value, key: Option<&str>, depth: usize) -> Value {
    if key.is_some_and(secret_key) && !matches!(v, Value::Number(_) | Value::Bool(_) | Value::Null)
    {
        return json!("[REDACTED]");
    }
    match v {
        Value::String(s) if key.is_some_and(|k| PATHS.contains(&k) || REFS.contains(&k)) => {
            json!(clipped(s, 4096))
        }
        Value::String(s) => json!(redacted(s, TEXT_LIMIT)),
        _ if depth >= 8 => json!("[Content clipped]"),
        Value::Array(a) => Value::Array(
            a.iter()
                .take(256)
                .map(|e| value(e, None, depth + 1))
                .collect(),
        ),
        Value::Object(m) => Value::Object(
            m.iter()
                .take(128)
                .map(|(k, e)| (k.clone(), value(e, Some(k), depth + 1)))
                .collect(),
        ),
        other => other.clone(),
    }
}
fn arguments(raw: &Value) -> Value {
    if !raw.is_object() {
        return json!({});
    }
    let out = value(raw, None, 0);
    // A whole input past the display bound is kept as its clipped text, never dropped.
    let encoded = out.to_string();
    if encoded.len() > 4 * TEXT_LIMIT {
        return json!({"input": redacted(&encoded, TEXT_LIMIT)});
    }
    out
}
/// The input in the shape the engine sent it: plain arguments, a JSON
/// string of them, an `{input}` wrapper or an MCP `{server, tool, arguments}` call.
fn input(raw: &Value) -> Option<Value> {
    let parsed;
    let raw = match raw.as_str() {
        Some(s) => {
            parsed = serde_json::from_str::<Value>(s).ok()?;
            &parsed
        }
        None => raw,
    };
    let out = if let (Some(server), Some(tool), true) = (
        raw["server"].as_str(),
        raw["tool"].as_str(),
        raw["arguments"].is_object(),
    ) {
        json!({"server":clipped(server, 256),"tool":clipped(tool, 256),"arguments":arguments(&raw["arguments"])})
    } else if raw["input"].is_object() {
        json!({"input":arguments(&raw["input"])})
    } else {
        arguments(raw)
    };
    let empty = out.as_object().is_some_and(|m| m.is_empty())
        || out
            .get("input")
            .is_some_and(|v| v.as_object().is_some_and(|m| m.is_empty()));
    (!empty).then_some(out)
}
/// The text a result carries, in the shapes both engines send: a plain string, text
/// blocks (`content`, `result.content`) or a structured object, never a diff or a terminal handle.
fn output_text(v: &Value, depth: usize) -> Option<String> {
    extract_output(v, depth, &mut false)
}
fn extract_output(v: &Value, depth: usize, captured_empty: &mut bool) -> Option<String> {
    if depth > 6 {
        return None;
    }
    if let Some(s) = v.as_str() {
        *captured_empty |= s.is_empty();
        return Some(s.to_owned());
    }
    if let Some(a) = v.as_array() {
        let parts: Vec<String> = a
            .iter()
            .take(64)
            .filter(|b| b["type"] != "diff" && b["type"] != "terminal")
            .filter_map(|b| extract_output(b, depth + 1, captured_empty))
            .filter(|s| !s.is_empty())
            .collect();
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    if !v.is_object() {
        return None;
    }
    for key in [
        "content",
        "text",
        "output",
        "stdout",
        "formatted_output",
        "result",
    ] {
        if let Some(t) = v
            .get(key)
            .and_then(|c| extract_output(c, depth + 1, captured_empty))
        {
            return Some(t);
        }
    }
    // A structured result (an MCP `structuredContent`, an error object) reads as its JSON.
    for key in ["structuredContent", "error"] {
        if !v[key].is_null() {
            return Some(unfenced(&v[key].to_string()).to_owned());
        }
    }
    None
}
/// The call's result as display text: bounded and credential-redacted like an input.
fn result_text(update: &Value, command: Option<bool>) -> Option<String> {
    let raw = &update["rawOutput"];
    let mut captured_empty = false;
    let text = extract_output(raw, 0, &mut captured_empty)
        .filter(|t| !t.is_empty())
        .or_else(|| {
            extract_output(&update["content"], 0, &mut captured_empty).filter(|t| !t.is_empty())
        })
        .or_else(|| {
            // Only the writer knows whether an untitled update belongs to
            // a command. Defer the fallback until its announcement is bound.
            if command? {
                for key in ["stderr", "message"] {
                    if let Some(text) = raw[key].as_str().filter(|s| !s.is_empty()) {
                        return Some(text.to_owned());
                    }
                }
                if !raw["error"].is_null() {
                    return Some(raw["error"].to_string());
                }
                return captured_empty.then(String::new);
            }
            (raw.is_object() && !raw.as_object().unwrap().is_empty()).then(|| raw.to_string())
        })?;
    Some(redacted(unfenced(&text), TEXT_LIMIT))
}
/// A code fence an engine wraps an error text in (claude-agent-acp sends
/// "```\n…\n```"), removed so the text reads as written.
fn unfenced(text: &str) -> &str {
    let t = text.trim();
    let Some(rest) = t.strip_prefix("```") else {
        return t;
    };
    let body = rest.split_once('\n').map_or("", |(_, b)| b);
    body.trim_end().strip_suffix("```").unwrap_or(body).trim()
}
/// Why a call was refused, in the runtime's own words: the `message` of a
/// `{code, message}` refusal (`content_refusal`), else, for a Cortex tool only,
/// its error text. An engine tool's output is never retained. Bounded, redacted.
fn failure(update: &Value, cortex: bool) -> Option<String> {
    let raw = &update["rawOutput"];
    let refused = update["status"] == "failed"
        || raw["isError"] == true
        || raw["result"]["isError"] == true
        || raw["error"].is_string()
        || raw["error"]["message"].is_string();
    if !refused {
        return None;
    }
    let mut texts: Vec<&str> = Vec::new();
    for blocks in [
        &update["content"],
        &raw["content"],
        &raw["result"]["content"],
    ] {
        for b in blocks
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .take(16)
        {
            texts.extend(
                [&b["content"]["text"], &b["text"]]
                    .iter()
                    .filter_map(|v| v.as_str()),
            );
        }
    }
    texts.extend(
        [raw, &raw["error"], &raw["error"]["message"]]
            .iter()
            .filter_map(|v| v.as_str()),
    );
    let reason = |v: &Value| {
        v["message"]
            .as_str()
            .or_else(|| v["hint"].as_str())
            .or_else(|| cortex.then(|| command_failure_hint(v)).flatten())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let structured = [
        &raw["structuredContent"],
        &raw["result"]["structuredContent"],
        raw,
    ]
    .into_iter()
    .find_map(reason);
    let message = structured
        .or_else(|| {
            texts.iter().find_map(|t| {
                let v: Value = serde_json::from_str(unfenced(t)).ok()?;
                reason(&v)
            })
        })
        .or_else(|| {
            cortex
                .then(|| texts.iter().map(|t| unfenced(t)).find(|t| !t.is_empty()))
                .flatten()
                .map(str::to_owned)
        })?;
    Some(redacted(message.trim(), 1000))
}
/// A command may have produced effects before failing. Use a fixed display hint
/// for known terminal receipts instead of dumping the raw result into the error.
fn command_failure_hint(v: &Value) -> Option<&'static str> {
    if v["settled"] != true
        || !v["tool_call_ref"]
            .as_str()
            .is_some_and(|r| r.starts_with("native-command:"))
    {
        return None;
    }
    Some(match v["failure"].as_str()? {
        "timeout" => "The command exceeded its time limit. Check its retained output and any effects before retrying.",
        "process_signalled" => "A signal ended the command. Check its retained output and any effects before retrying.",
        "owner_stopped" => "The command was stopped. Check its retained output and any effects; do not automatically restart it.",
        "runtime_stopped" => "Cortex stopped the command. Check its retained output and any effects before running it again.",
        "authority_changed" => "The command lost authority while running. Check its retained output and any effects before continuing.",
        "execution_policy_changed" => "The execution policy changed while the command was running. Check its retained output and any effects before continuing.",
        "authority_lease_lost" => "Cortex could no longer confirm the command’s authority lease. Check its retained output and any effects before continuing.",
        "stop_origin_unknown" => "The command stopped and the source of the stop is unknown. Check its retained output and any effects before continuing.",
        "wait_failed" | "interrupted_or_timeout" => "Cortex could not confirm a normal command exit. Inspect the retained receipt and reconcile any effects before retrying.",
        _ => return None,
    })
}

/// The first JSON value of a reply text. A refusal envelope leads the reply; inline
/// read pages or further blocks may follow it, so the whole text is not one document
/// and its length is irrelevant. Only the leading value is trusted as an envelope.
fn leading_json(text: &str) -> Option<Value> {
    let t = text.trim();
    let body = match t.strip_prefix("```") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, b)| b),
        None => t,
    };
    serde_json::Deserializer::from_str(body.trim_start())
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// Retain a diagnostic category even when the adapter only sent status=failed.
fn failure_detail(update: &Value, prior: &Value, cortex: bool) -> Value {
    fn code(v: &Value) -> Option<&str> {
        v.as_str().filter(|s| {
            (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && !crate::machine::secret_name(s)
                && redacted(s, 64) == *s
        })
    }

    let raw = &update["rawOutput"];
    let result = &raw["result"];
    let parsed = cortex
        .then(|| {
            output_text(raw, 0)
                .or_else(|| output_text(&update["content"], 0))
                .and_then(|text| leading_json(&text))
        })
        .flatten()
        .unwrap_or(Value::Null);
    let envelope = [
        &result["structuredContent"],
        &raw["structuredContent"],
        &parsed,
        raw,
    ];
    let reported = cortex
        .then(|| {
            [&raw["error"]["data"]["code"], &raw["error"]["code"]]
                .into_iter()
                .chain(envelope.iter().map(|v| &v["code"]))
                .chain(envelope.iter().map(|v| &v["error"]))
                .chain(envelope.iter().map(|v| &v["failure"]))
                .find_map(code)
        })
        .flatten();
    let kind = update["kind"].as_str().or_else(|| prior["kind"].as_str());
    let exit = [
        &raw["exitCode"],
        &raw["exit_code"],
        &result["exit_code"],
        &result["structuredContent"]["exit_code"],
        &raw["structuredContent"]["exit_code"],
        &parsed["exit_code"],
    ]
    .into_iter()
    .find_map(Value::as_i64);
    let (code, reason) = if let Some(code) = reported {
        (code, "tool_reported_code")
    } else if exit.is_some_and(|exit| exit != 0) {
        ("command_exit_nonzero", "command_reported_exit_code")
    } else if raw["error"]["code"].is_number() {
        ("tool_rpc_failed", "rpc_error_without_tool_code")
    } else {
        (
            match (cortex, kind) {
                (true, _) => "cortex_tool_failed",
                (_, Some("edit")) => "native_edit_failed",
                (_, Some("execute")) => "native_command_failed",
                _ => "native_tool_failed",
            },
            "engine_reported_failure_without_code",
        )
    };
    json!({"code":code,"reason":reason,"exit_code":exit})
}

// Codex ACP 2.6.0 types MCP starts. ToolCallReports.withoutUnchangedFields
// drops the repeated rawInput on completion. The result and the transport
// error remain separate. Never decode a wrapper in result text.
fn codex_cortex_tool(update: &Value) -> Option<&str> {
    let input = &update["rawInput"];
    let tool = input["tool"].as_str()?;
    (input["server"] == "cortex"
        && input["arguments"].is_object()
        && (1..=128).contains(&tool.len())
        && tool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    .then_some(tool)
}

fn validated_rpc_field(
    error: &Value,
    tool: &str,
    arguments: &Value,
    role: &str,
    stage: Option<&str>,
) -> Option<(Option<String>, &'static str)> {
    let wrapped = if let Some(message) = error["message"]
        .as_str()
        .filter(|_| error.as_object().is_some_and(|object| object.len() == 1))
    {
        let prefix = format!(
            "tool call error: tool call failed for `cortex/{tool}`\n\nCaused by:\n    Mcp error: -32602: "
        );
        if message.len() > 2048 {
            return None;
        }
        Some(message.strip_prefix(&prefix)?)
    } else if error["code"] == -32602 {
        None
    } else {
        return None;
    };
    // Recompute the field against Cortex's own advertised schema. This ties
    // metadata to a known tool and excludes arbitrary text in error.data.
    let (channel_role, profile) = if role == "orchestrator" {
        ("coordinator", None)
    } else {
        ("worker", Some(role))
    };
    let schema = cortex_engine::schema::catalogue(channel_role, profile, stage)
        .ok()?
        .into_iter()
        .find(|entry| entry["name"] == tool)?;
    let Err(cortex_engine::Error::InvalidField { field, reason }) =
        cortex_engine::schema::validate(&schema["inputSchema"], arguments)
    else {
        return None;
    };
    let data =
        json!({"code":"invalid_arguments","field":field,"reason":reason,"hint":VALIDATION_HINT});
    // Both the original short message and the current actionable message
    // must match verbatim, including the complete recomputed error data.
    let current = invalid_field_message(&field, reason);
    if let Some(body) = wrapped {
        if body != format!("{current}({data})") && body != format!("invalid_arguments({data})") {
            return None;
        }
    } else if error.as_object()?.len() != 3
        || error["data"] != data
        || (error["message"] != current && error["message"] != "invalid_arguments")
    {
        return None;
    }
    // Unexpected-property paths contain caller-controlled names. Keep the
    // code for that refusal, never the unknown name (even one shaped like a field).
    let safe_field = reason != "unexpected_property"
        && field.len() <= 128
        && !field
            .split(['.', '[', ']'])
            .any(crate::machine::secret_name)
        && redacted(&field, 128) == field;
    Some((safe_field.then_some(field), reason))
}

/// Codex wraps JSON-RPC refusals as a single transport error message.
/// Require the full gateway message and data, including the static hint.
fn wrapped_refusal<'a>(error: &'a Value, tool: &str) -> Option<&'a str> {
    if !matches!(tool, "result_submit" | "read_batch") || error.as_object()?.len() != 1 {
        return None;
    }
    let message = error["message"].as_str().filter(|s| s.len() <= 2048)?;
    let body = message.strip_prefix(&format!(
        "tool call error: tool call failed for `cortex/{tool}`\n\nCaused by:\n    Mcp error: -32001: authority_refused: "
    ))?;
    let (code, rest) = body.split_once(": ")?;
    if crate::machine::secret_name(code)
        || !(crate::native_tool_errors::authority(code)
            || crate::native_tool_errors::known_hint(code).is_some()
            || matches!(
                code,
                "invalid_result_intent"
                    | "required_report_unavailable"
                    | "review_revision_unavailable"
            ))
    {
        return None;
    }
    let hint = cortex_engine::gateway::refusal_hint(code);
    let data = json!({"code":code,"retryable":false,"hint":hint});
    (rest == format!("{hint}({data})")).then_some(code)
}

fn project_codex_mcp_failure(
    update: &Value,
    prior: &Value,
    safe: &mut Value,
    role: &str,
    stage: Option<&str>,
) {
    // Only an absent input can be a delta. Never substitute prior fields
    // for an explicit null, a changed server, or a malformed completion.
    let source = if update.get("rawInput").is_none()
        && update["sessionUpdate"] == "tool_call_update"
        && prior["cortexMcpInputComplete"] == true
    {
        prior
    } else {
        update
    };
    let Some(tool) = codex_cortex_tool(source) else {
        return;
    };
    // Write only our whitelist-checked identity, not engine-supplied activity
    // metadata. prior_call resolves it in this task and exact attempt/call.
    if update["sessionUpdate"] == "tool_call"
        && update["_meta"]["is_mcp_tool_call"] == true
        && update["kind"] == "execute"
        && matches!(update["status"].as_str(), Some("pending" | "in_progress"))
        && update["title"] == format!("mcp.cortex.{tool}")
    {
        safe["_meta"]["cortexMcpTool"] = json!(tool);
        if safe["rawInput"] == update["rawInput"] {
            safe["_meta"]["cortexMcpInputComplete"] = json!(true);
        }
        return;
    }
    if update["sessionUpdate"] != "tool_call_update"
        || safe["status"] != "failed"
        || prior["cortexMcpTool"] != tool
    {
        return;
    }
    // The static credential refusal is only meaningful for the same metadata
    // read that was announced. Reject changed arguments and clipped inputs.
    let arguments = &source["rawInput"]["arguments"];
    if tool == "project_read"
        && (arguments["metadata_only"] == true
            || prior["rawInput"]["arguments"]["metadata_only"] == true)
        && (prior["rawInput"]["arguments"] != *arguments || !arguments["path"].is_string())
    {
        return;
    }
    let raw = &update["rawOutput"];
    let direct = raw
        .as_str()
        .and_then(|_| crate::native_tool_errors::registered_activity_refusal(tool, arguments, raw));
    if direct.is_none() {
        let Some(output) = raw.as_object() else {
            return;
        };
        // The adapter serializes {result:item.result,error:item.error}.
        // An undefined result is omitted by JSON.stringify. Accept only the
        // isolated transport slot, with an exact matching announcement.
        let error_only = output.len() == 1
            && output.contains_key("error")
            && output["error"].is_object()
            && prior["rawInput"]["arguments"] == *arguments
            && update.get("content").is_none();
        if !error_only
            && !(output.len() == 2 && output.contains_key("result") && output.contains_key("error"))
        {
            return;
        }
    }
    let (code, field) = if let Some(code) = direct {
        (code, None)
    } else if let Some(code) = wrapped_refusal(&raw["error"], tool) {
        if !raw["result"].is_null() || prior["rawInput"]["arguments"] != *arguments {
            return;
        }
        safe["failure"] = json!(format!(
            "{code}: {}",
            cortex_engine::gateway::refusal_hint(code)
        ));
        safe.as_object_mut()
            .expect("display tool update")
            .remove("rawOutput");
        (code, None)
    } else if raw["result"].is_null() {
        let Some((field, reason)) =
            validated_rpc_field(&raw["error"], tool, arguments, role, stage)
        else {
            return;
        };
        // Do not retain the adapter wrapper or a caller-provided unexpected
        // field in the new diagnostic. Existing display redaction is unchanged.
        safe["_meta"]["cortexToolFailure"]["validation_reason"] = json!(reason);
        safe["failure"] = match &field {
            Some(field) => json!(invalid_field_message(field, reason)),
            None => json!(VALIDATION_HINT),
        };
        safe.as_object_mut()
            .expect("display tool update")
            .remove("rawOutput");
        ("invalid_arguments", field)
    } else if raw["error"].is_null() {
        let Some(code) =
            crate::native_tool_errors::registered_activity_refusal(tool, arguments, &raw["result"])
        else {
            return;
        };
        (code, None)
    } else {
        return;
    };
    let failure = &mut safe["_meta"]["cortexToolFailure"];
    failure["code"] = json!(code);
    failure["reason"] = json!("tool_reported_code");
    failure["tool"] = json!(tool);
    if let Some(field) = field {
        failure["field"] = json!(field);
    }
}

/// Display only the meaning of a batch envelope, not its read bodies. Inspect the
/// full observed reply before the normal display output can be clipped.
fn batch_display(update: &Value, safe: &mut Value) -> bool {
    let raw = &update["rawOutput"];
    if !raw["error"].is_null() {
        return false; // Keep the engine's transport refusal.
    }
    let parsed;
    let envelope = [
        &raw["result"]["structuredContent"],
        &raw["structuredContent"],
        raw,
    ]
    .into_iter()
    .find(|v| v.is_object() && (v["results"].is_array() || v["code"].is_string()));
    let envelope = match envelope {
        Some(value) => value,
        None => {
            let Some(text) = output_text(raw, 0).or_else(|| output_text(&update["content"], 0))
            else {
                return false;
            };
            let Ok(value) = serde_json::from_str::<Value>(unfenced(&text)) else {
                return false;
            };
            parsed = value;
            &parsed
        }
    };
    if let (Some(code), Some(field), Some(tool), Some(reason)) = (
        envelope["code"].as_str(),
        envelope["field"].as_str(),
        envelope["tool"].as_str(),
        envelope["reason"].as_str(),
    ) {
        if code == "invalid_arguments" {
            safe["failure"] = json!(redacted(
                &format!("No reads ran. {tool}: {field} ({reason})."),
                1000
            ));
            return true;
        }
    }
    let Some(items) = envelope["results"]
        .as_array()
        .filter(|a| (1..=8).contains(&a.len()))
    else {
        return false;
    };
    let (mut paged, mut deferred, mut images, mut errors, mut unrun) =
        (0, 0, 0, Vec::new(), Vec::new());
    let mut members = Vec::with_capacity(items.len());
    let mut causes = Vec::new();
    for item in items {
        let (Some(id), Some(tool)) = (item["id"].as_str(), item["tool"].as_str()) else {
            return false;
        };
        let status = match item["status"].as_str() {
            Some("ok") => {
                let page = &item["result"];
                if [
                    "next_cursor",
                    "next_offset",
                    "next_column",
                    "next_answered_after",
                ]
                .iter()
                .any(|key| page[*key].is_string() || page[*key].is_number())
                {
                    paged += 1;
                    "paged"
                } else {
                    "ok"
                }
            }
            Some("deferred") if item["reason"] == "image_requires_individual_read" => {
                images += 1;
                "image_deferred"
            }
            Some("deferred") => {
                deferred += 1;
                "deferred"
            }
            Some("error") => {
                let code = item["error"]["code"]
                    .as_str()
                    .filter(|code| {
                        code.len() <= 64
                            && !crate::machine::secret_name(code)
                            && (crate::native_tool_errors::known_hint(code).is_some()
                                || *code == "result_too_large")
                    })
                    .unwrap_or("read_batch_member_failed");
                causes.push(code);
                errors.push(format!("{id} ({tool}: {code})"));
                "error"
            }
            Some("not_run") => {
                let reason = if item["reason"] == "batch_budget_exhausted" {
                    "batch_budget_exhausted"
                } else {
                    "read_batch_member_not_run"
                };
                causes.push(reason);
                unrun.push(format!("{id} ({tool}: {reason})"));
                "not_run"
            }
            _ => return false,
        };
        members.push(json!({"id":redacted(id, 64),"tool":redacted(tool, 64),"status":status}));
    }
    // Keep individual outcomes identifiable even when a read body clips the display text.
    safe["batchResults"] = json!(members);
    let mut notices = Vec::new();
    if paged > 0 {
        notices.push(format!("More pages to read ({paged})."));
    }
    if deferred > 0 {
        notices.push(format!(
            "Results retained for a separate read ({deferred})."
        ));
    }
    if images > 0 {
        notices.push(format!("Images require an individual read ({images})."));
    }
    if !notices.is_empty() {
        safe["batchNotice"] = json!(notices.join(" "));
    }
    let mut problems = Vec::new();
    if !errors.is_empty() {
        problems.push(format!("Failed: {}.", errors.join(", ")));
    }
    if !unrun.is_empty() {
        problems.push(format!("Did not run: {}.", unrun.join(", ")));
    }
    if problems.is_empty() {
        // Don't hide a transport failure or an unexplained incomplete envelope.
        return envelope["outcome"] == "complete"
            && safe["status"] != "failed"
            && raw["isError"] != true
            && raw["result"]["isError"] != true;
    }
    safe["failure"] = json!(redacted(&problems.join(" "), 1000));
    if safe["status"] == "failed" && envelope["outcome"] == "incomplete" {
        causes.sort_unstable();
        causes.dedup();
        let code = match causes.as_slice() {
            [code] => *code,
            _ => "read_batch_multiple_failures",
        };
        safe["_meta"]["cortexToolFailure"] = json!({
            "code":code,"reason":"read_batch_incomplete","tool":"read_batch",
            "causes":causes,"exit_code":null
        });
    }
    true
}

/// A successful wait can report a failed command. Only an explicit MCP success
/// reply for this exact tool and a settled bound receipt can correct the display
/// status. Opaque engine failures and contradictory RPC errors stay failed.
fn observed_command_wait(update: &Value, title: Option<&str>) -> bool {
    if !matches!(
        title,
        Some("mcp__cortex__command_wait" | "mcp.cortex.command_wait")
    ) {
        return false;
    }
    let raw = &update["rawOutput"];
    if !raw["error"].is_null() || raw["isError"] == true || raw["result"]["isError"] == true {
        return false;
    }
    [raw, &raw["result"]].into_iter().any(|reply| {
        let v = &reply["structuredContent"];
        reply["isError"] == false
            && v["settled"] == true
            && v["tool_call_ref"]
                .as_str()
                .is_some_and(|r| r.starts_with("native-command:"))
            && matches!(
                v["operation"].as_str(),
                Some("command_run" | "outside_command")
            )
            && match v["state"].as_str() {
                Some("exited") => v["complete"] == true && v["exit_code"].as_i64().is_some(),
                Some("incomplete") => v["complete"] == false,
                _ => false,
            }
    })
}

fn codebase_index_abort(update: &Value, title: Option<&str>) -> Option<Value> {
    if !matches!(
        title,
        Some(
            "mcp.codebase-memory-mcp.index_repository"
                | "mcp__codebase-memory-mcp__index_repository"
        )
    ) {
        return None;
    }
    let raw = &update["rawOutput"];
    let text = output_text(raw, 0).or_else(|| output_text(&update["content"], 0))?;
    let payload: Value = serde_json::from_str(unfenced(&text)).ok()?;
    if payload["stage"] != "before_publication" {
        return None;
    }
    let status = payload["status"].as_str()?;
    let available = payload.get("previous_index_available")?;
    if !matches!(
        (status, available.as_bool()),
        ("index_bootstrap_aborted", Some(false)) | ("index_refresh_aborted", Some(true))
    ) && !(status == "index_aborted" && available.is_null())
    {
        return None;
    }
    let reason = match status {
        "index_bootstrap_aborted" => "code_index_bootstrap_aborted_before_publication",
        "index_refresh_aborted" => "code_index_refresh_aborted_before_publication",
        _ => "code_index_aborted_before_publication",
    };
    let mut failure = json!({
        "code": status,"reason":reason,"stage":"before_publication",
        "tool":"index_repository","previous_index_available":available,
    });
    if payload["cause"] == "semantic_manifest_failed" {
        failure["cause"] = json!("semantic_manifest_failed");
    }
    Some(failure)
}

/// The attempt and role always come from the writer's bound channel. An
/// untitled update may depend on the announcement in an earlier savepoint.
fn bind_update(update: &Value, safe: &mut Value, attempt: &str, prior: &Value, role: &str) {
    let call = safe["toolCallId"].as_str().expect("selected display id");
    safe["toolCallId"] = json!(format!("{attempt}:{call}"));
    if safe["sessionUpdate"] == "compaction_update" {
        return;
    }
    if let Some(title) = safe["title"].as_str() {
        safe["title"] = json!(format!("{role}: {title}"));
    }
    let own = update["kind"].as_str().filter(|k| KINDS.contains(k));
    let title = update["title"].as_str().or_else(|| prior["title"].as_str());
    let cortex = title.is_some_and(|t| t.contains("mcp__cortex__") || t.contains("mcp.cortex."));
    let tool = update["title"].as_str().or_else(|| {
        prior["title"]
            .as_str()?
            .strip_prefix(role)?
            .strip_prefix(": ")
    });
    let batch = matches!(
        tool.or(title),
        Some("mcp__cortex__read_batch" | "mcp.cortex.read_batch")
    );
    if safe["status"] == "failed" && observed_command_wait(update, tool) {
        safe["status"] = json!("completed");
    } else if !(batch && batch_display(update, safe)) {
        if let Some(reason) = failure(update, cortex) {
            safe["failure"] = json!(reason);
        }
    }
    if let Some(failure) = codebase_index_abort(update, tool) {
        safe["_meta"]["cortexToolFailure"] = failure;
    } else if safe["status"] == "failed" {
        if safe["_meta"]["cortexToolFailure"].is_null() {
            safe["_meta"]["cortexToolFailure"] = failure_detail(update, prior, cortex);
        }
        if matches!(
            tool,
            Some("mcp.cortex.command_wait" | "mcp__cortex__command_wait")
        ) && safe["failure"]
            .as_str()
            .and_then(|message| message.lines().last())
            .is_some_and(|line| {
                line.trim()
                    .eq_ignore_ascii_case("user cancelled MCP tool call")
            })
        {
            safe["failure"] = json!("The engine reported that the wait was interrupted. Retry the identical wait or look up the retained command status.");
            safe["_meta"]["cortexToolFailure"] = json!({
                "code":"command_wait_interrupted","reason":"engine_reported_cancellation"
            });
        }
    }
    if safe.get("rawInput").is_none() {
        if let Some(raw) = prior.get("rawInput") {
            safe["rawInput"] = raw.clone();
        }
    }
    // Codex also labels ordinary MCP tools as execute.
    let command = matches!(
        tool,
        Some(
            "mcp.cortex.command_run"
                | "mcp__cortex__command_run"
                | "mcp.cortex.outside_command"
                | "mcp__cortex__outside_command"
        )
    ) || (own.or_else(|| prior["kind"].as_str()) == Some("execute")
        && !tool.is_some_and(|t| t.starts_with("mcp.") || t.starts_with("mcp__"))
        && update["_meta"]["is_mcp_tool_call"] != true);
    if safe.get("rawOutput").is_none() {
        if let Some(text) = result_text(update, Some(command))
            .or_else(|| prior["rawOutput"].as_str().map(str::to_owned))
        {
            safe["rawOutput"] = Value::String(text);
        }
    }
    if let Some(failure) = safe
        .get_mut("_meta")
        .and_then(|meta| meta.get_mut("cortexToolFailure"))
        .and_then(Value::as_object_mut)
    {
        failure.insert("role".into(), json!(role));
    }
}

// Redact the potentially large fields once on the submitting session. The
// writer still resolves split calls, overrides and producer identity in order.
fn select_fields(update: &Value, safe: &mut Value) {
    if let Some(kind) = update["kind"].as_str().filter(|k| KINDS.contains(k)) {
        safe["kind"] = json!(kind);
    }
    if let Some(raw) = update.get("rawInput").and_then(input) {
        safe["rawInput"] = raw;
    }
    if let Some(text) = result_text(update, None) {
        safe["rawOutput"] = Value::String(text);
    }
    if let Some(a) = update["locations"].as_array() {
        let locations = a
            .iter()
            .take(16)
            .filter_map(|l| {
                let path = l["path"].as_str().filter(|p| !p.is_empty())?;
                let mut one = json!({"path":clipped(path, 4096)});
                if let Some(line) = l["line"].as_u64() {
                    one["line"] = json!(line);
                }
                Some(one)
            })
            .collect::<Vec<_>>();
        if !locations.is_empty() {
            safe["locations"] = json!(locations);
        }
    }
    if let Some(a) = update["content"].as_array() {
        // Only diff blocks: text and terminal content (read bodies, outputs) stay out.
        let diffs = a
            .iter()
            .filter(|b| b["type"] == "diff")
            .take(16)
            .filter_map(|b| {
                let path = b["path"].as_str()?;
                let mut one = json!({"type":"diff","path":clipped(path, 4096)});
                for k in ["oldText", "newText"] {
                    if let Some(s) = b[k].as_str() {
                        one[k] = json!(redacted(s, 16_000));
                    }
                }
                Some(one)
            })
            .collect::<Vec<_>>();
        if !diffs.is_empty() {
            safe["content"] = json!(diffs);
        }
    }
}
enum Display {
    /// Text plus the engine's own message identity when it supplied one.
    Message(String, Option<String>),
    Update(Value),
}
fn prepare_display(params: &Value, session: &str) -> CoreResult<Option<Display>> {
    if params["sessionId"] != session {
        return Err(CoreError::Refused("native_activity_session_mismatch"));
    }
    let update = &params["update"];
    Ok(match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") if update["content"]["type"] == "text" => {
            update["content"]["text"].as_str().map(|s| {
                let id = update["messageId"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                    .map(str::to_owned);
                Display::Message(clipped(s, 16_000), id)
            })
        }
        Some(kind @ ("tool_call" | "tool_call_update")) => {
            let Some(call) = update["toolCallId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512)
            else {
                return Ok(None);
            };
            let mut safe = json!({"sessionUpdate":kind,"toolCallId":call});
            if let Some(title) = update["title"].as_str() {
                // A shell call's title is its command line: redact it like the command.
                safe["title"] = Value::String(redacted(title, 1000));
            }
            if let Some(status) = update["status"]
                .as_str()
                .filter(|s| matches!(*s, "pending" | "in_progress" | "completed" | "failed"))
            {
                safe["status"] = json!(status);
            }
            select_fields(update, &mut safe);
            if let Some(notice) = update["_meta"].get("cortexMcpServerStatus") {
                safe["_meta"]["cortexMcpServerStatus"] = notice.clone();
            }
            Some(Display::Update(safe))
        }
        // The runtime's own marker of a completed compaction (see `record_update`):
        // a divider in the Workspace conversation. The call-style identity keeps a
        // worker's compaction on that worker's page.
        Some("compaction_update") if update["status"] == "completed" => update["compactionId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .map(|id| {
                Display::Update(json!({"sessionUpdate":"compaction_update",
                    "toolCallId":format!("compaction:{id}"),"status":"completed"}))
            }),
        _ => None,
    })
}
/// The title and kind this task's display history retained for an untitled
/// update's call, read only when the update carries something to select.
fn prior_call(
    db: &rusqlite::Connection,
    task: &str,
    attempt: &str,
    update: &Value,
) -> CoreResult<Value> {
    let Some(call) = split_tool_call(update) else {
        return Ok(json!({}));
    };
    // The call's announcement (`tool_call`) carries its title and kind. It is recent, so each
    // session's history is read backwards along its (session, seq) index and stops there.
    let sessions = db
        .prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=? LIMIT 3")?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let id = format!("{attempt}:{call}");
    let updates = journal::tool_updates(db)?;
    for session in &sessions {
        let row: Option<(i64, String)> = db
            .prepare(&format!(
                "SELECT seq,update_json FROM {updates} WHERE session_id=?
               AND tool_call_id=? AND json_extract(update_json,'$.sessionUpdate')='tool_call'
               AND json_type(update_json,'$.title')='text' ORDER BY seq DESC LIMIT 1"
            ))?
            .query_row((session, &id), |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((seq, raw)) = row {
            let raw = journal::resolve(db, session, seq, "update", raw)?;
            let mut prior = prior_fields(&serde_json::from_str(&raw).unwrap_or(Value::Null));
            if prior_requires_unique_input(update, &prior) {
                // A second start, changed input or earlier completion makes
                // an omitted input ambiguous. The writer rechecks this even
                // when a producer prepared a line from a pending start.
                let other: bool = db.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {updates}
                        WHERE session_id=? AND tool_call_id=? AND seq<>?)"
                    ),
                    (session, &id, seq),
                    |row| row.get(0),
                )?;
                if other {
                    prior["cortexMcpInputComplete"] = Value::Bool(false);
                }
            }
            return Ok(prior);
        }
    }
    Ok(prior_fields(&Value::Null))
}

fn prior_requires_unique_input(update: &Value, prior: &Value) -> bool {
    update["status"] == "failed"
        && update.get("rawInput").is_none()
        && prior["cortexMcpInputComplete"] == true
}

fn file_prior_call(
    display: &FileDisplay<'_>,
    root: &std::path::Path,
    binding: &DisplayBinding,
    update: &Value,
) -> CoreResult<Value> {
    let Some(call) = split_tool_call(update) else {
        return Ok(json!({}));
    };
    let Some((session, seq, raw, has_other)) =
        display.prior(&binding.task, &binding.attempt, call)?
    else {
        return Ok(prior_fields(&Value::Null));
    };
    let raw = journal::resolve_update_in(root, &session, seq, raw)?;
    let mut prior = prior_fields(&serde_json::from_str(&raw).unwrap_or(Value::Null));
    if has_other && prior_requires_unique_input(update, &prior) {
        prior["cortexMcpInputComplete"] = Value::Bool(false);
    }
    Ok(prior)
}

fn split_tool_call(update: &Value) -> Option<&str> {
    if update["sessionUpdate"] == "tool_call_update" && update.get("title").is_none() {
        return update["toolCallId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512);
    }
    None
}

fn prior_fields(v: &Value) -> Value {
    let mut prior = json!({"title":v["title"],"kind":v["kind"]});
    if let Some(raw) = v.get("rawInput").and_then(input) {
        prior["rawInput"] = raw;
    }
    if let Some(tool) = v["_meta"]["cortexMcpTool"].as_str() {
        prior["cortexMcpTool"] = json!(tool);
        if v["_meta"]["cortexMcpInputComplete"] == true && prior["rawInput"] == v["rawInput"] {
            prior["cortexMcpInputComplete"] = json!(true);
        }
    }
    prior
}
/// Records one engine update in display history. Pending message chunks can share a
/// durable stream line. Its history index and deferred tool updates publish before
/// later ordinary writes such as a turn's settle event or an owner message.
pub(crate) async fn record(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    engine_session: &str,
    engine: cortex_engine::environment::EngineKind,
    params: Value,
) -> CoreResult<()> {
    record_in_turn(executor, credential, engine_session, engine, params, None).await
}

/// OpenCode exposes an ACP execute wrapper, without an identity shared with
/// the nested MCP requests. Keep separate attempt-bound rows for successful
/// reads and refused result submissions. Never attach them to a wrapper by order
/// or wall-clock proximity.
pub(crate) async fn record_project_reads(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    session: &str,
    engine: cortex_engine::environment::EngineKind,
    name: &str,
    reply: &Value,
) {
    if engine != cortex_engine::environment::EngineKind::OpenCode {
        return;
    }
    let data = &reply["structuredContent"];
    if name == "result_submit" && reply["isError"] == true && data["recorded"] == false {
        if let Some(code) = data["code"].as_str().filter(|code| {
            (1..=64).contains(&code.len())
                && code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && !crate::machine::secret_name(code)
                && redacted(code, 64) == *code
        }) {
            if let Ok(id) = crate::native_effects::identity() {
                let params = json!({"sessionId":session,"update":{
                    "sessionUpdate":"tool_call","toolCallId":format!("gateway-result:{id}"),
                    "kind":"other","title":"mcp__cortex__result_submit","status":"failed",
                    "rawOutput":{"structuredContent":{"code":code},"isError":true}
                }});
                let _ = record(executor, credential, session, engine, params).await;
            }
        }
        return;
    }
    let mut paths = Vec::<String>::new();
    let mut observe = |result: &Value| {
        let Some(path) = result["path"].as_str() else {
            return;
        };
        if result["exists"] != false
            && path.len() <= 4096
            && path.trim() == path
            && !path.chars().any(char::is_control)
            && !path.contains(':')
            && crate::native_project::safe(path).is_ok()
            && crate::machine::redact_display_text(path) == path
            && !paths.iter().any(|seen| seen == path)
        {
            paths.push(path.to_owned());
        }
    };
    match name {
        "project_read" if reply["isError"] == false => observe(data),
        "read_batch" => {
            for item in data["results"].as_array().into_iter().flatten().take(8) {
                if item["tool"] == "project_read" && item["status"] == "ok" {
                    observe(&item["result"]);
                }
            }
        }
        _ => return,
    }
    if paths.is_empty() {
        return;
    }
    let Ok(id) = crate::native_effects::identity() else {
        return;
    };
    for (index, path) in paths.into_iter().enumerate() {
        let params = json!({"sessionId":session,"update":{
            "sessionUpdate":"tool_call","toolCallId":format!("gateway-read:{id}:{index}"),
            "kind":"read","title":"mcp__cortex__project_read","status":"completed",
            "rawInput":{"path":path}
        }});
        // A missing display binding cannot change the gateway response.
        let _ = record(executor, credential, session, engine, params).await;
    }
}

/// The newest still-pending message job of one stream: the chunks that directly follow it
/// are appended to its text instead of becoming rows of their own.
struct PendingChunk {
    executor: std::sync::Weak<StoreExecutor>,
    ticket: u64,
    /// The channel's [`bump_epoch`] value when the job was queued.
    epoch: u64,
    engine_id: Option<String>,
    reply_turn: Option<String>,
    shared: Arc<Mutex<PendingText>>,
}
struct PendingText {
    text: String,
    /// Set by the writer when it takes the text: later chunks start a new job.
    taken: bool,
}
/// One stored row never grows past this many bytes of coalesced text.
const COALESCE_BYTES: usize = 16 * 1024;
type PendingKey = (String, String);
fn epochs() -> &'static Mutex<HashMap<String, u64>> {
    static EPOCHS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    EPOCHS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn epoch(channel: &str) -> u64 {
    held(epochs()).get(channel).copied().unwrap_or(0)
}
/// Ends the open chunk run of one channel: called for every Cortex tool call dispatched
/// for the channel (a question, permission or decision card is created inside one), and for
/// every display update that is not a chunk. Later chunks then start a row of their own,
/// so text streamed after such an event never joins text streamed before it.
pub(crate) fn bump_epoch(channel: &str) {
    *held(epochs()).entry(channel.to_owned()).or_insert(0) += 1;
}
fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
fn pending_chunks() -> &'static Mutex<HashMap<PendingKey, PendingChunk>> {
    static PENDING: OnceLock<Mutex<HashMap<PendingKey, PendingChunk>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

type AnnouncementKey = (String, String, String);
fn pending_announcements() -> &'static Mutex<VecDeque<(AnnouncementKey, Value)>> {
    static PENDING: OnceLock<Mutex<VecDeque<(AnnouncementKey, Value)>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn announcement_key(credential: &Credential, session: &str, call: &str) -> AnnouncementKey {
    (
        credential.channel_id.clone(),
        session.to_owned(),
        call.to_owned(),
    )
}

fn remember_announcement(key: AnnouncementKey, prior: Value) {
    const LIMIT: usize = 512;
    let mut pending = held(pending_announcements());
    pending.retain(|(existing, _)| existing != &key);
    if pending.len() == LIMIT {
        pending.pop_front();
    }
    pending.push_back((key, prior));
}

fn producer_prior(
    committed: &mut Value,
    credential: &Credential,
    session: &str,
    update: &Value,
) -> bool {
    let Some(call) = split_tool_call(update) else {
        return true;
    };
    let key = announcement_key(credential, session, call);
    let mut pending = held(pending_announcements());
    let candidate = pending.iter().find(|(existing, _)| existing == &key);
    if committed["title"].is_string() {
        // Drop the input from memory as soon as the same announcement is visible.
        if candidate.is_some_and(|(_, prior)| prior == &*committed) {
            pending.retain(|(existing, _)| existing != &key);
        }
        return true;
    }
    if let Some((_, prior)) = candidate {
        *committed = prior.clone();
        return true;
    }
    false
}

/// Queues one streamed message chunk. A chunk that directly follows a chunk of the same
/// message can join its pending row across activity from other tasks. An update
/// in this task, an ordinary write, a different message or a turn boundary
/// always ends that run. Each task has its own display sequence.
fn coalesced_chunk(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    engine_session: &str,
    text: String,
    engine_id: Option<String>,
    reply_turn: Option<String>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> CoreResult<()> {
    let key = (credential.channel_id.clone(), engine_session.to_owned());
    let mut pending = held(pending_chunks());
    let now = epoch(&credential.channel_id);
    if let Some(open) = pending.get(&key) {
        if open.executor.ptr_eq(&Arc::downgrade(executor))
            && open.epoch == now
            && open.engine_id == engine_id
            && open.reply_turn == reply_turn
            && executor.extend_display(credential.display_task(), open.ticket, || {
                let mut shared = held(&open.shared);
                if shared.taken || shared.text.len() + text.len() > COALESCE_BYTES {
                    return false;
                }
                shared.text.push_str(&text);
                true
            })
        {
            drop(permit);
            return Ok(());
        }
    }
    let shared = Arc::new(Mutex::new(PendingText { text, taken: false }));
    let take_text = {
        let shared = Arc::clone(&shared);
        move || {
            let mut shared = held(&shared);
            shared.taken = true;
            std::mem::take(&mut shared.text)
        }
    };
    let take_for_fallback = take_text.clone();
    let source = (
        credential.clone(),
        engine_session.to_owned(),
        engine_id.clone(),
        reply_turn.clone(),
    );
    let bind_source = source.clone();
    let file_source = source.clone();
    let live_key = json!((
        &credential.channel_id,
        engine_session,
        &engine_id,
        &reply_turn,
        now
    ))
    .to_string();
    let ticket = executor.write_live_file(
        credential.display_task(),
        live_key,
        take_text,
        move |display| {
            let (credential, engine_session, engine_id, reply_turn) = file_source;
            bind_file_chunk(
                display,
                &credential,
                &engine_session,
                engine_id.as_deref(),
                reply_turn.as_deref(),
            )
        },
        move |db| {
            let (credential, engine_session, engine_id, reply_turn) = bind_source;
            bind_chunk(
                db,
                &credential,
                &engine_session,
                engine_id.as_deref(),
                reply_turn.as_deref(),
            )
        },
        move |db| {
            let _permit = permit;
            let (credential, engine_session, engine_id, reply_turn) = source;
            record_message_tx(
                db,
                &credential,
                &engine_session,
                &take_for_fallback(),
                engine_id.as_deref(),
                reply_turn.as_deref(),
            )
            .map(|_| ())
        },
    )?;
    if pending.len() >= 256 {
        pending.retain(|_, open| !held(&open.shared).taken);
    }
    pending.insert(
        key,
        PendingChunk {
            executor: Arc::downgrade(executor),
            ticket,
            epoch: now,
            engine_id,
            reply_turn,
            shared,
        },
    );
    Ok(())
}

pub(crate) async fn record_in_turn(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    engine_session: &str,
    engine: cortex_engine::environment::EngineKind,
    mut params: Value,
    reply_turn: Option<&str>,
) -> CoreResult<()> {
    let credential = credential.clone();
    let engine_session = engine_session.to_owned();
    // Classification needs no store: an update with no display row writes nothing.
    match prepare_display(&params, &engine_session)? {
        None => Ok(()),
        Some(Display::Message(text, engine_id)) => {
            let reply_turn = reply_turn.map(str::to_owned);
            let permit = executor.acquire_history_permit().await?;
            coalesced_chunk(
                executor,
                &credential,
                &engine_session,
                text,
                engine_id,
                reply_turn,
                Some(permit),
            )
        }
        // A tool update is observational. The executor orders it with text and
        // preceding announcements for this task, including across turn settlement.
        Some(Display::Update(safe)) => {
            // The late diagnostic checks still need the exact result. Only
            // Codex MCP validation also compares the original arguments.
            let mut update = params["update"].take();
            if let Some(fields) = update.as_object_mut() {
                fields.remove("locations");
                if engine != cortex_engine::environment::EngineKind::Codex {
                    fields.remove("rawInput");
                }
            }
            bump_epoch(&credential.channel_id);
            let task = credential.display_task().to_owned();
            // Wait for this worker's file on its own producer, outside the project
            // transaction. The ordered publisher rechecks binding and split calls.
            let file_history = executor.task_history_available();
            let reader = executor
                .screen_reader()
                .filter(|_| file_history || safe["sessionUpdate"] != "compaction_update");
            let journal_root = reader.as_ref().map(|reader| reader.key().directory());
            let (credential, engine_session, update, safe, staged) = if let Some(reader) = reader {
                tokio::task::spawn_blocking(move || -> CoreResult<_> {
                    let staged = stage_tool_update(
                        &reader,
                        &credential,
                        &engine_session,
                        &update,
                        &safe,
                        engine,
                        file_history,
                    )?;
                    Ok((credential, engine_session, update, safe, staged))
                })
                .await
                .map_err(|_| CoreError::Refused("history_stream_failed"))??
            } else {
                (
                    credential,
                    engine_session,
                    update,
                    safe,
                    StagedToolUpdate::default(),
                )
            };
            let StagedToolUpdate {
                prepared,
                announcement,
                file_snapshot,
            } = staged;
            let announcement = announcement.and_then(|prior| {
                let call = update["toolCallId"].as_str()?;
                let key = announcement_key(&credential, &engine_session, call);
                Some((key, prior))
            });
            // Staged rows share one task, including its optional display mirror.
            // Both routes recheck the binding, positions and prior in the
            // ordered publication snapshot, even for a pending announcement.
            if let Some(root) = journal_root.filter(|_| file_snapshot || !prepared.is_empty()) {
                let needs_prior = split_tool_call(&update).is_some();
                if !file_snapshot {
                    executor
                        .write_prepared_display_async(&task, needs_prior, move |db, staged| {
                            let snapshot =
                                UpdateSnapshot::read(db, &credential, &engine_session, &update)?;
                            prepare_file_update_rows(
                                &root, &prepared, snapshot, &update, safe, engine, staged,
                            )
                        })
                        .await?;
                } else {
                    executor
                        .write_file_display_async(&task, needs_prior, move |display, staged| {
                            let snapshot = UpdateSnapshot::read_file(
                                display,
                                &root,
                                &credential,
                                &engine_session,
                                &update,
                            )?;
                            prepare_file_update_rows(
                                &root, &prepared, snapshot, &update, safe, engine, staged,
                            )
                        })
                        .await?;
                }
            } else {
                executor
                    .write_task_display_async(&task, move |db| {
                        record_update_tx(db, &credential, &engine_session, &update, safe, engine)
                    })
                    .await?;
            }
            if let Some((key, prior)) = announcement {
                remember_announcement(key, prior);
            }
            Ok(())
        }
    }
}

#[derive(Default)]
struct StagedToolUpdate {
    prepared: Vec<journal::PreparedUpdate>,
    announcement: Option<Value>,
    file_snapshot: bool,
}

fn stage_tool_update(
    reader: &cortex_core::Store,
    credential: &Credential,
    engine_session: &str,
    update: &Value,
    safe: &Value,
    engine: cortex_engine::environment::EngineKind,
    file_history: bool,
) -> CoreResult<StagedToolUpdate> {
    let root = reader.key().directory();
    let open = |snapshot: UpdateSnapshot| {
        let UpdateSnapshot {
            binding,
            prior,
            positions,
        } = snapshot;
        let mut value = safe.clone();
        finish_display(&binding, update, &mut value, &prior, engine);
        let announcement = (value["sessionUpdate"] == "tool_call" && value["title"].is_string())
            .then(|| prior_fields(&value));
        let mut pending = Vec::new();
        for position in positions {
            let Some(row) = journal::PendingWorkerUpdate::open_in(
                &root,
                &position.session,
                &binding.attempt,
                &value,
            )?
            else {
                // One missing target sends the entire update to the ordered writer.
                return Ok((Vec::new(), announcement));
            };
            pending.push(row);
        }
        Ok((pending, announcement))
    };
    let observe = || -> CoreResult<_> {
        if file_history {
            match reader.with_file_display_reader(credential.display_task(), |display| {
                let mut snapshot =
                    UpdateSnapshot::read_file(display, &root, credential, engine_session, update)?;
                if safe["sessionUpdate"] == "compaction_update" {
                    return Ok((Vec::new(), None));
                }
                // The writer rechecks the prior after preceding display jobs.
                if !producer_prior(&mut snapshot.prior, credential, engine_session, update) {
                    // A split without a known announcement has no final body yet.
                    // Bind it once at publication, without waiting for a producer lock.
                    return Ok((Vec::new(), None));
                }
                open(snapshot)
            }) {
                Ok(Some((pending, announcement))) => return Ok((pending, announcement, true)),
                Ok(None) | Err(CoreError::Refused("unsupported_display_client")) => {
                    if safe["sessionUpdate"] == "compaction_update" {
                        return Ok((Vec::new(), None, false));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        reader.read(|db| {
            let mut snapshot = UpdateSnapshot::read(db, credential, engine_session, update)?;
            if !producer_prior(&mut snapshot.prior, credential, engine_session, update) {
                // The writer's preceding jobs may supply a prior we cannot see.
                return Ok((Vec::new(), None, false));
            }
            let (pending, announcement) = open(snapshot)?;
            Ok((pending, announcement, false))
        })
    };
    let (pending, announcement, file_snapshot) = match observe() {
        Ok(observed) => observed,
        Err(CoreError::Refused("native_activity_binding_invalid")) => {
            return Ok(StagedToolUpdate::default());
        }
        Err(error) => return Err(error),
    };
    let prepared = pending
        .into_iter()
        .map(journal::PendingWorkerUpdate::append)
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(StagedToolUpdate {
        prepared,
        announcement,
        file_snapshot,
    })
}
/// Only an acknowledged transcript write can attest to a live steering reply.
/// Blank and non-message updates still follow the ordinary display path.
pub(crate) async fn record_steering_reply(
    executor: &StoreExecutor,
    credential: &Credential,
    engine_session: &str,
    handoff: i64,
    params: &Value,
    reply_turn: Option<&str>,
) -> CoreResult<Option<i64>> {
    let Some(Display::Message(text, engine_id)) = prepare_display(params, engine_session)? else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let credential = credential.clone();
    let engine_session = engine_session.to_owned();
    let reply_turn = reply_turn.map(str::to_owned);
    executor.write_steering_reply(credential.display_task().to_owned(), move |db| {
        let identity = cortex_core::channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        if identity.task != credential.display_task() {
            return Err(CoreError::Refused("native_activity_binding_invalid"));
        }
        let Some((session, seq)) = record_message_tx(
            db, &credential, &engine_session, &text, engine_id.as_deref(), reply_turn.as_deref(),
        )? else {
            return Ok(None);
        };
        cortex_core::lifecycle::event_tx(db, &identity.task, "NATIVE_STEERING_REPLY_CHUNK", json!({
            "channel_id":credential.channel_id, "handoff":handoff, "display_session":session, "seq":seq,
        })).map(Some)
    })?.await.map_err(|_| CoreError::Refused("native_host_closed"))?
}

/// Append the Workspace-only display boundary in the same writer transaction as turn settlement.
pub(crate) fn close_reply_tx(db: &rusqlite::Connection, task: &str, turn: &str) -> CoreResult<()> {
    record_workspace_update_tx(
        db,
        task,
        &json!({"sessionUpdate":"workspace_reply_closed","replyTurn":turn,
            "toolCallId":format!("workspace-reply-closed:{turn}")}),
    )
}

/// Append a runtime-authored update to every native display session in the transaction.
pub(crate) fn record_workspace_update_tx(
    db: &rusqlite::Connection,
    task: &str,
    update: &Value,
) -> CoreResult<()> {
    let sessions = db
        .prepare(
            "SELECT s.session_id,
                max(coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=s.session_id),-1),
                    coalesce((SELECT max(seq) FROM host_updates WHERE session_id=s.session_id),-1))+1
             FROM acp_host_sessions s WHERE s.task_id=?1 AND s.client_info=?2",
        )?
        .query_map((task, r#"{"name":"cortex-native"}"#), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let update = journal::DisplayUpdate::new(update);
    let at = cortex_core::now();
    for (session, seq) in sessions {
        let body = update.store(db, &session, seq)?;
        db.execute(
            "INSERT INTO host_updates(session_id,seq,update_json,created_at) VALUES (?,?,?,?)",
            (session, seq, body, &at),
        )?;
    }
    Ok(())
}

struct DisplayBinding {
    task: String,
    attempt: String,
    role: String,
    stage: Option<String>,
}

fn display_binding(
    db: &rusqlite::Connection,
    credential: &Credential,
    engine_session: &str,
) -> CoreResult<DisplayBinding> {
    // Final updates may arrive after result_submit revoked the channel. Bind
    // them to the persisted exact attempt/session/current epoch, not readiness
    // or task state. An old owner can never append into a replacement session.
    let mut rows = db
        .prepare(
            "SELECT c.task_id,c.attempt_id,p.role_id,
                (SELECT n.stage FROM runtime_nodes n
                 WHERE n.task_id=c.task_id AND n.assignment_ref=p.idempotency_key)
                FROM trusted_channels c
                JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
                JOIN delegation_provisioning p ON p.channel_id=c.channel_id AND p.task_id=c.task_id
                    AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
                WHERE c.channel_id=? AND p.engine_session_ref=? AND c.task_id=?",
        )?
        .query_map(
            (
                &credential.channel_id,
                engine_session,
                credential.display_task(),
            ),
            |r| {
                Ok(DisplayBinding {
                    task: r.get(0)?,
                    attempt: r.get(1)?,
                    role: r.get(2)?,
                    stage: r.get(3)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    match rows.len() {
        1 => Ok(rows.remove(0)),
        _ => Err(CoreError::Refused("native_activity_binding_invalid")),
    }
}

struct DisplayPosition {
    session: String,
    seq: i64,
    workspace: bool,
}

fn display_positions(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<DisplayPosition>> {
    // Chunks continue in both display sessions after a coordinator question commits.
    // Earlier callbacks in this task's batch may have advanced either session.
    // Keep the committed maximum indexed rather than scanning the UNION view.
    let staged = if db.table_exists(Some("temp"), "activity_rows")? {
        ",coalesce((SELECT max(seq) FROM temp.activity_rows WHERE session_id=s.session_id),-1)"
    } else {
        ""
    };
    let positions = db
        .prepare(&format!(
            "SELECT s.session_id,
                max(coalesce((SELECT max(seq) FROM main.host_transcript WHERE session_id=s.session_id),-1),
                    coalesce((SELECT max(seq) FROM main.host_updates WHERE session_id=s.session_id),-1){staged})+1,
                s.client_info=?2
             FROM acp_host_sessions s
             WHERE s.task_id=?1 AND (s.client_info=?2 OR json_extract(s.client_info,'$.name')='cortex-rust-acp')",
        ))?
        .query_map((task, r#"{"name":"cortex-native"}"#), |r| {
            Ok(DisplayPosition {
                session: r.get(0)?,
                seq: r.get(1)?,
                workspace: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if positions.len() > 2 {
        return Err(CoreError::Refused("native_activity_binding_ambiguous"));
    }
    Ok(positions)
}

fn message_id(
    db: &rusqlite::Connection,
    binding: &DisplayBinding,
    channel: &str,
    position: &DisplayPosition,
    engine_id: Option<&str>,
    reply_turn: Option<&str>,
) -> CoreResult<String> {
    // A settled turn between adjacent chunks ends the message, even when the
    // engine omits a message ID and the transcript has no intervening row.
    let previous: Option<Option<String>> = db
        .query_row(
            PREVIOUS_MESSAGE_SQL,
            (&position.session, position.seq - 1, &binding.task, channel),
            |r| r.get(0),
        )
        .optional()?;
    Ok(bound_message_id(
        &binding.attempt,
        position,
        engine_id,
        reply_turn,
        previous.flatten(),
    ))
}

fn bound_message_id(
    attempt: &str,
    position: &DisplayPosition,
    engine_id: Option<&str>,
    reply_turn: Option<&str>,
    previous: Option<String>,
) -> String {
    use cortex_core::projections::WORKSPACE_REPLY_PREFIX;

    let DisplayPosition {
        session,
        seq,
        workspace,
    } = position;
    let mut own = format!("{attempt}:");
    if let Some(turn) = reply_turn.filter(|_| *workspace) {
        own.push_str(WORKSPACE_REPLY_PREFIX);
        own.push_str(turn);
        own.push(':');
    }
    let engine_id = engine_id.filter(|id| !id.starts_with(WORKSPACE_REPLY_PREFIX));
    match (engine_id, previous) {
        (Some(id), _) => format!("{own}{id}"),
        (None, Some(id)) if id.starts_with(&own) => id,
        _ => format!("{own}{session}:{seq}"),
    }
}

fn bind_file_chunk(
    display: &FileDisplay<'_>,
    credential: &Credential,
    engine_session: &str,
    engine_id: Option<&str>,
    reply_turn: Option<&str>,
) -> CoreResult<Vec<LiveTarget>> {
    let (task, attempt, _, _, positions) = display.snapshot(
        credential.display_task(),
        &credential.channel_id,
        engine_session,
    )?;
    positions
        .into_iter()
        .map(|(session, seq, workspace)| {
            let previous =
                display.previous_message(&task, &credential.channel_id, &session, seq - 1)?;
            let position = DisplayPosition {
                session,
                seq,
                workspace,
            };
            let message_id = bound_message_id(&attempt, &position, engine_id, reply_turn, previous);
            Ok(LiveTarget {
                session: position.session,
                seq,
                message_id,
            })
        })
        .collect()
}

fn bind_chunk(
    db: &rusqlite::Connection,
    credential: &Credential,
    engine_session: &str,
    engine_id: Option<&str>,
    reply_turn: Option<&str>,
) -> CoreResult<Vec<LiveTarget>> {
    let binding = display_binding(db, credential, engine_session)?;
    display_positions(db, &binding.task)?
        .into_iter()
        .map(|position| {
            let message_id = message_id(
                db,
                &binding,
                &credential.channel_id,
                &position,
                engine_id,
                reply_turn,
            )?;
            Ok(LiveTarget {
                session: position.session,
                seq: position.seq,
                message_id,
            })
        })
        .collect()
}

fn record_message_tx(
    db: &rusqlite::Transaction<'_>,
    credential: &Credential,
    engine_session: &str,
    text: &str,
    engine_id: Option<&str>,
    reply_turn: Option<&str>,
) -> CoreResult<Option<(String, i64)>> {
    let mut receipt = None;
    for target in bind_chunk(db, credential, engine_session, engine_id, reply_turn)? {
        let LiveTarget {
            session,
            seq,
            message_id,
        } = target;
        let body = journal::store_body(db, &session, seq, "text", text)?;
        let inserted = db
            .query_one(
                "INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
                 VALUES (?,?,'agent_message',?,?,?) RETURNING seq",
                (&session, seq, body, message_id, cortex_core::now()),
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if inserted == Some(seq) && receipt.is_none() {
            receipt = Some((session, seq));
        }
    }
    Ok(receipt)
}

fn finish_display(
    binding: &DisplayBinding,
    update: &Value,
    safe: &mut Value,
    prior: &Value,
    engine: cortex_engine::environment::EngineKind,
) {
    let DisplayBinding {
        attempt,
        role,
        stage,
        ..
    } = binding;
    bind_update(update, safe, attempt, prior, role);
    if engine == cortex_engine::environment::EngineKind::OpenCode
        && update["title"].as_str().map(str::trim) == Some("execute")
    {
        safe["cortexProjectReadRows"] = json!(true);
    }
    if engine == cortex_engine::environment::EngineKind::Codex {
        project_codex_mcp_failure(update, prior, safe, role, stage.as_deref());
    }
    if let Some(failure) = safe
        .get_mut("_meta")
        .and_then(|meta| meta.get_mut("cortexToolFailure"))
        .and_then(Value::as_object_mut)
    {
        failure.insert("engine".into(), json!(engine.name()));
    }
}

type HostUpdateRow = (String, i64, String, String);
type FileDisplaySnapshot = (
    String,
    String,
    String,
    Option<String>,
    Vec<(String, i64, bool)>,
);

struct UpdateSnapshot {
    binding: DisplayBinding,
    prior: Value,
    positions: Vec<DisplayPosition>,
}

impl UpdateSnapshot {
    fn read_file(
        display: &FileDisplay<'_>,
        root: &std::path::Path,
        credential: &Credential,
        engine_session: &str,
        update: &Value,
    ) -> CoreResult<Self> {
        let mut snapshot = Self::from_file(display.snapshot(
            credential.display_task(),
            &credential.channel_id,
            engine_session,
        )?);
        snapshot.prior = file_prior_call(display, root, &snapshot.binding, update)?;
        Ok(snapshot)
    }

    fn from_file((task, attempt, role, stage, positions): FileDisplaySnapshot) -> Self {
        Self {
            binding: DisplayBinding {
                task,
                attempt,
                role,
                stage,
            },
            prior: json!({}),
            positions: positions
                .into_iter()
                .map(|(session, seq, workspace)| DisplayPosition {
                    session,
                    seq,
                    workspace,
                })
                .collect(),
        }
    }

    fn read(
        db: &rusqlite::Connection,
        credential: &Credential,
        engine_session: &str,
        update: &Value,
    ) -> CoreResult<Self> {
        let binding = display_binding(db, credential, engine_session)?;
        let prior = prior_call(db, &binding.task, &binding.attempt, update)?;
        let positions = display_positions(db, &binding.task)?;
        Ok(Self {
            binding,
            prior,
            positions,
        })
    }
}

fn build_update_rows(
    snapshot: UpdateSnapshot,
    update: &Value,
    mut safe: Value,
    engine: cortex_engine::environment::EngineKind,
    staged: &[HostUpdateRow],
    mut store: impl FnMut(&journal::DisplayUpdate<'_>, &str, i64, Option<&str>) -> CoreResult<String>,
) -> CoreResult<Vec<HostUpdateRow>> {
    let UpdateSnapshot {
        binding,
        prior,
        positions,
    } = snapshot;
    finish_display(&binding, update, &mut safe, &prior, engine);
    // Incoming ACP sessions replay verbatim. Keep the compaction divider
    // in the Workspace session only.
    let workspace_only = safe["sessionUpdate"] == "compaction_update";
    let row = journal::DisplayUpdate::new(&safe);
    let mut rows = Vec::new();
    for position in positions {
        if workspace_only && !position.workspace {
            continue;
        }
        let session = &position.session;
        // Direct batches keep earlier updates outside SQL until publication.
        let mut seq = position.seq;
        for (_, prior_seq, _, _) in staged.iter().filter(|row| row.0 == *session) {
            let next = prior_seq
                .checked_add(1)
                .ok_or(CoreError::Refused("invalid_task_history"))?;
            seq = seq.max(next);
        }
        let attempt = (!workspace_only).then_some(binding.attempt.as_str());
        let body = store(&row, session, seq, attempt)?;
        rows.push((position.session, seq, body, cortex_core::now()));
    }
    Ok(rows)
}

fn prepare_file_update_rows(
    root: &std::path::Path,
    prepared: &[journal::PreparedUpdate],
    snapshot: UpdateSnapshot,
    update: &Value,
    safe: Value,
    engine: cortex_engine::environment::EngineKind,
    staged: &[HostUpdateRow],
) -> CoreResult<Vec<HostUpdateRow>> {
    build_update_rows(
        snapshot,
        update,
        safe,
        engine,
        staged,
        |row, session, seq, attempt| {
            let Some(attempt) = attempt else {
                return row.store_compaction_in(root, session, seq);
            };
            for staged in prepared {
                if let Some(reference) = staged.publish_in(root, session, seq, attempt, row)? {
                    return Ok(reference);
                }
            }
            // A late split can require a different body from the staged line.
            // The writer can use its own stream if the producer holds the journal.
            row.store_worker_in(root, session, seq, attempt)
        },
    )
}

fn record_update_tx(
    db: &rusqlite::Transaction<'_>,
    credential: &Credential,
    engine_session: &str,
    update: &Value,
    safe: Value,
    engine: cortex_engine::environment::EngineKind,
) -> CoreResult<()> {
    let snapshot = UpdateSnapshot::read(db, credential, engine_session, update)?;
    let rows = build_update_rows(
        snapshot,
        update,
        safe,
        engine,
        &[],
        |row, session, seq, attempt| match attempt {
            Some(attempt) => row.store_worker(db, session, seq, attempt),
            None => row.store(db, session, seq),
        },
    )?;
    let mut insert = db.prepare("INSERT INTO host_updates VALUES (?,?,?,?)")?;
    for row in rows {
        insert.execute(row)?;
    }
    Ok(())
}

const PREVIOUS_MESSAGE_SQL: &str =
    "SELECT h.message_id FROM host_transcript h WHERE h.session_id=? AND h.seq=? AND h.kind='agent_message'
     AND coalesce((SELECT max(e.created_at) FROM runtime_events e
        WHERE e.task_id=? AND e.type='NATIVE_TURN_SETTLED'
        AND json_extract(e.payload_json,'$.channel_id')=?) < h.created_at, 1)";

#[cfg(test)]
mod tests {
    use super::*;

    fn display(
        params: &Value,
        session: &str,
        attempt: &str,
        role: &str,
        prior: &Value,
    ) -> CoreResult<Option<Display>> {
        let mut item = prepare_display(params, session)?;
        if let Some(Display::Update(safe)) = &mut item {
            bind_update(&params["update"], safe, attempt, prior, role);
        }
        Ok(item)
    }

    #[test]
    fn prepared_fields_are_redacted_before_admission_and_bound_to_the_actual_call() {
        let params = json!({"sessionId":"wire","update":{
            "sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed",
            "rawInput":{"path":"файл","secret":"must-hide"},
            "rawOutput":{"exit_code":0},
            "content":[{"type":"diff","path":"файл","newText":"updated"}]
        }});
        let Some(Display::Update(mut safe)) = prepare_display(&params, "wire").unwrap() else {
            panic!("missing prepared tool result");
        };
        assert_eq!(safe["toolCallId"], "c");
        assert_eq!(safe["rawInput"]["secret"], "[REDACTED]");
        assert_eq!(safe["content"][0]["newText"], "updated");
        assert!(safe.get("rawOutput").is_none());
        let mut ordinary = safe.clone();
        bind_update(&params["update"], &mut ordinary, "a", &json!({}), "worker");
        assert_eq!(ordinary["toolCallId"], "a:c");
        assert_eq!(ordinary["rawOutput"], r#"{"exit_code":0}"#);

        let prior = json!({"title":"worker: Bash","kind":"execute","rawInput":{"path":"old"}});
        bind_update(&params["update"], &mut safe, "b", &prior, "worker");
        assert_eq!(safe["toolCallId"], "b:c");
        assert_eq!(safe["rawInput"]["path"], "файл");
        assert!(safe.get("rawOutput").is_none());
    }

    #[test]
    fn indexed_settled_turn_maximum_matches_exists_with_or_without_index() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(cortex_core::store::schema::SQL).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES
                ('s',1,'agent_message','x','old','000001'),
                ('s',2,'agent_message','x','equal','001500'),
                ('s',3,'agent_message','x','new','002001'),
                ('s',4,'user_message','x','user','002001'),
                ('s',5,'agent_message','x',NULL,'002001');
             WITH RECURSIVE sample(n, seed) AS (
                VALUES (1, 71) UNION ALL
                SELECT n+1, (seed*48271)%2147483647 FROM sample WHERE n<2000
             )
             INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
             SELECT CASE n%3 WHEN 0 THEN 'other' ELSE 't' END,
                CASE n%7 WHEN 0 THEN 'NOISE' ELSE 'NATIVE_TURN_SETTLED' END,
                'runtime',json_object('channel_id','c'||(seed%9)),printf('%06d',n)
             FROM sample;
             INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
             VALUES ('t','NATIVE_TURN_SETTLED','runtime',json_object('channel_id','exact'),'001500');
             ANALYZE;",
        ).unwrap();
        let original = "SELECT h.message_id FROM host_transcript h
            WHERE h.session_id=? AND h.seq=? AND h.kind='agent_message'
            AND NOT EXISTS(SELECT 1 FROM runtime_events e
                WHERE e.task_id=? AND e.type='NATIVE_TURN_SETTLED'
                AND json_extract(e.payload_json,'$.channel_id')=? AND e.created_at>=h.created_at)";
        let assert_equivalent = || {
            for task in ["t", "other", "missing"] {
                for channel in (0..10).map(|n| format!("c{n}")).chain(["exact".into()]) {
                    for seq in 0..=5 {
                        let query = |sql| -> Option<Option<String>> {
                            db.query_row(sql, ("s", seq, task, &channel), |r| r.get(0))
                                .optional()
                                .unwrap()
                        };
                        assert_eq!(
                            query(PREVIOUS_MESSAGE_SQL),
                            query(original),
                            "{task}/{channel}/{seq}"
                        );
                    }
                }
            }
        };
        let plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {PREVIOUS_MESSAGE_SQL}"))
            .unwrap()
            .query_map(("s", 1, "t", "c1"), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|row| row.contains("runtime_events_settled_channel_time")
                    && row.contains("task_id=? AND <expr>=?")),
            "{plan:?}"
        );
        assert_equivalent();
        db.execute_batch("DROP INDEX runtime_events_settled_channel_time")
            .unwrap();
        assert_equivalent();
    }
    /// The next chunk number is two indexed maxima; it equals the former scan of both tables.
    #[test]
    fn next_chunk_number_equals_the_whole_session_scan() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(cortex_core::store::schema::SQL).unwrap();
        let next = |s: &str| -> (i64, i64) {
            let fast = db.query_row(
                "SELECT max(coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),
                    coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?1),-1))+1",
                (s,), |r| r.get(0)).unwrap();
            let scan = db.query_row(
                "SELECT coalesce(max(seq),-1)+1 FROM (SELECT seq FROM host_transcript WHERE session_id=? UNION ALL SELECT seq FROM host_updates WHERE session_id=?)",
                (s, s), |r| r.get(0)).unwrap();
            (fast, scan)
        };
        db.pragma_update(None, "foreign_keys", "OFF").unwrap();
        assert_eq!(next("s"), (0, 0));
        for n in 0..5 {
            db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,created_at) VALUES ('s',?,'agent_message','x','t')", [n]).unwrap();
        }
        assert_eq!(next("s"), (5, 5));
        db.execute("INSERT INTO host_updates VALUES ('s',9,'{}','t')", [])
            .unwrap();
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,created_at) VALUES ('other',40,'agent_message','x','t')", []).unwrap();
        assert_eq!(next("s"), (10, 10));
        assert_eq!(next("other"), (41, 41));
        assert_eq!(next("none"), (0, 0));
    }
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::{self, TaskMachine},
        OpenMode, ProjectKey, Store, StoreChannel,
    };
    /// A coordinator channel bound to engine session `wire` and one Workspace display
    /// session `display`, served by a real store executor.
    struct Streaming {
        root: std::path::PathBuf,
        key: ProjectKey,
        executor: Option<Arc<StoreExecutor>>,
        credential: Credential,
    }

    #[test]
    fn four_interleaved_tasks_share_one_pending_write_per_message() {
        let s = Streaming::new();
        let ex = s.executor();
        let credentials = s.additional_credentials();
        // The old global tail ticket could never join two chunks in this
        // round-robin workload. Measure both queues once a busy writer resumes.
        for inline in [false, true] {
            let (release, gate) = std::sync::mpsc::channel();
            let barrier = ex
                .publication(move |_| {
                    gate.recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    Ok(())
                })
                .unwrap();
            let before = ex.submitted();
            for _ in 0..128 {
                for (credential, session) in std::iter::once((&s.credential, "wire"))
                    .chain(credentials.iter().map(|(c, name)| (c, *name)))
                {
                    if inline {
                        let credential = credential.clone();
                        ex.write_deferred(move |db| {
                            let binding = display_binding(db, &credential, session)?;
                            for position in display_positions(db, &binding.task)? {
                                let id = message_id(db, &binding, &credential.channel_id, &position, None, None)?;
                                db.execute(
                                    "INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
                                     VALUES (?,?,'agent_message','x',?,?)",
                                    (&position.session, position.seq, id, cortex_core::now()),
                                )?;
                            }
                            Ok(())
                        }).unwrap();
                    } else {
                        coalesced_chunk(ex, credential, session, "x".into(), None, None, None)
                            .unwrap();
                    }
                }
            }
            let admitted = ex.submitted() - before;
            let committed = ex.write(|_| Ok(())).unwrap();
            let start = std::time::Instant::now();
            release.send(()).unwrap();
            barrier.blocking_recv().unwrap().unwrap();
            committed.blocking_recv().unwrap().unwrap();
            eprintln!(
                "four interleaved streams inline={inline} jobs={admitted} drain={:?}",
                start.elapsed()
            );
            assert_eq!(admitted, if inline { 512 } else { 4 });
            ex.write(move |db| {
                for session in ["display", "fourth", "second", "third"] {
                    let mut stmt = db.prepare(
                        "SELECT seq,text FROM host_transcript WHERE session_id=? ORDER BY seq",
                    )?;
                    let mut rows = stmt.query([session])?;
                    let first = rows.next()?.expect("stream row");
                    assert_eq!(first.get::<_, i64>(0)?, 0);
                    let raw: String = first.get(1)?;
                    assert!(raw.starts_with(journal::stream::PREFIX));
                    assert_eq!(
                        journal::resolve(db, session, 0, "text", raw)?,
                        "x".repeat(128)
                    );
                    if inline {
                        for seq in 1..=128 {
                            let row = rows.next()?.expect("inline row");
                            assert_eq!(row.get::<_, i64>(0)?, seq);
                            assert_eq!(row.get::<_, String>(1)?, "x");
                        }
                    }
                    assert!(rows.next()?.is_none());
                }
                Ok(())
            })
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
        }
    }

    #[test]
    fn four_live_streams_keep_appending_while_sqlite_cannot_publish() {
        exercise_live_streams_under_sqlite_lock(Streaming::new(), false);
    }

    #[test]
    fn workspace_task_history_preserves_text_and_divider_order_on_shutdown() {
        use cortex_engine::environment::EngineKind;
        let mut s = Streaming::with_executor(StoreExecutor::open_workspace);
        let root = s.root.to_string_lossy().into_owned();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let attempt = s
            .executor()
            .write(move |db| {
                db.execute(
                    "INSERT INTO acp_host_sessions VALUES ('client',?,'t',?,'{}','[]','now',NULL)",
                    (root, r#"{"name":"cortex-rust-acp"}"#),
                )?;
                Ok(
                    db.query_row("SELECT attempt_id FROM trusted_channels", [], |row| {
                        row.get::<_, String>(0)
                    })?,
                )
            })
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
        runtime.block_on(async {
            s.chunk("before").await;
            s.tool("first").await;
            let send = |params| {
                record(
                    s.executor(),
                    &s.credential,
                    "wire",
                    EngineKind::Claude,
                    params,
                )
            };
            let wrong = json!({"sessionId":"other","update":{
                "sessionUpdate":"tool_call","toolCallId":"foreign","title":"Read"}});
            assert!(matches!(
                send(wrong).await,
                Err(CoreError::Refused("native_activity_session_mismatch"))
            ));
            s.chunk("middle").await;
            send(
                json!({"sessionId":"wire","update":{"sessionUpdate":"compaction_update",
                "compactionId":"marker","status":"completed"}}),
            )
            .await
            .unwrap();
            s.chunk("after").await;
            s.tool("last").await;
        });
        // No flush or ordinary write between admission and close.
        drop(s.executor.take());
        s.executor = Some(Arc::new(
            StoreExecutor::open_workspace(s.key.clone()).unwrap(),
        ));
        assert_eq!(
            runtime.block_on(s.rows()),
            vec![
                (0, "before".into(), Some(format!("{attempt}:display:0"))),
                (1, format!("{attempt}:first"), None),
                (2, "middle".into(), Some(format!("{attempt}:display:2"))),
                (3, format!("{attempt}:compaction:marker"), None),
                (4, "after".into(), Some(format!("{attempt}:display:4"))),
                (5, format!("{attempt}:last"), None),
            ]
        );
        s.executor()
            .read(move |db| {
                // The divider is Workspace-only. The second tool has a
                // different position in each of the two session journals.
                for (session, last) in [("display", 5_i64), ("client", 4)] {
                    for (seq, call) in [(1_i64, "first"), (last, "last")] {
                        let raw: String = db.query_row(
                            "SELECT update_json FROM host_updates WHERE session_id=? AND seq=?",
                            (session, seq),
                            |row| row.get(0),
                        )?;
                        let pointer: Value = serde_json::from_str(&raw)?;
                        assert!(pointer["_cortexHistoryV1"]["position"].is_string());
                        let body = journal::resolve(db, session, seq, "update", raw)?;
                        let row: Value = serde_json::from_str(&body)?;
                        assert_eq!(row["toolCallId"], format!("{attempt}:{call}"));
                    }
                }
                Ok(())
            })
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn busy_split_worker_file_preserves_update_and_peer_receipt() {
        use cortex_engine::environment::EngineKind;
        use sha2::{Digest, Sha256};
        use std::{fs, time::Duration};
        use tokio::time::timeout;

        let mut fixture = Streaming::with_executor(StoreExecutor::open_workspace);
        let peers = fixture.additional_credentials();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let output = "untitled split result\nwith exact Unicode β";
        let attempt = runtime.block_on(async {
            let executor = fixture.executor();
            let update = |value: Value| {
                record(
                    executor,
                    &fixture.credential,
                    "wire",
                    EngineKind::Claude,
                    json!({"sessionId":"wire","update":value}),
                )
            };
            update(json!({"sessionUpdate":"tool_call","toolCallId":"known",
                "title":"Read","kind":"read","status":"pending"}))
            .await
            .unwrap();
            let attempt = executor
                .write(|db| {
                    Ok(db.query_row(
                        "SELECT attempt_id FROM trusted_channels WHERE task_id='t'",
                        [],
                        |row| row.get::<_, String>(0),
                    )?)
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            let file = fixture.key.directory().join("history-jsonl").join(format!(
                "{:x}-{:x}.jsonl",
                Sha256::digest(b"display"),
                Sha256::digest(attempt.as_bytes())
            ));
            let held = fs::File::open(&file).unwrap();
            held.lock().unwrap();
            let length = held.metadata().unwrap().len();
            let limit = Duration::from_secs(5);

            // No preceding title for this call. The ordered writer must bind
            // the final body itself while the producer file is unavailable.
            timeout(limit, async {
                update(
                    json!({"sessionUpdate":"tool_call_update","toolCallId":"split",
                    "status":"completed","rawOutput":output}),
                )
                .await
                .unwrap();
                let peer = executor
                    .write_channel_receipt(peers[0].0.clone(), |db, _, identity| {
                        assert_eq!(identity.task, "second");
                        lifecycle::request_tx(
                            db,
                            &identity.task,
                            &identity.principal,
                            "split-peer",
                            "read_status",
                            &json!({}),
                            || Ok(json!({"recorded":true})),
                        )
                    })
                    .unwrap();
                assert_eq!(peer.await.unwrap().unwrap(), json!({"recorded":true}));
                executor
                    .write(|db| {
                        assert_eq!(
                            db.query_row(
                                "SELECT count(*) FROM host_updates WHERE session_id='display'",
                                [],
                                |row| row.get::<_, i64>(0)
                            )?,
                            2
                        );
                        Ok(())
                    })
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
            })
            .await
            .expect("a locked worker journal blocked the project writer");
            assert_eq!(held.metadata().unwrap().len(), length);
            drop(held);
            update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"known",
                "status":"completed","rawOutput":"after unlock"}),
            )
            .await
            .unwrap();
            executor.write(|_| Ok(())).unwrap().await.unwrap().unwrap();
            attempt
        });
        drop(fixture.executor.take());
        let reopened = StoreExecutor::open_workspace(fixture.key.clone()).unwrap();
        reopened.read(move |db| {
            let sql = "SELECT update_json FROM host_updates WHERE session_id='display' AND seq=?";
            for seq in 0..=2 {
                let raw: String = db.query_row(sql, [seq], |row| row.get(0))?;
                assert!(journal::is_reference("update", &raw));
                assert!(!raw.contains(output));
                let pointer: Value = serde_json::from_str(&raw)?;
                assert_eq!(pointer["_cortexHistoryV1"]["stream"] == "transaction", seq == 1);
                let value: Value = serde_json::from_str(&journal::resolve(db, "display", seq, "update", raw)?)?;
                if seq == 1 {
                    assert_eq!(value, json!({"sessionUpdate":"tool_call_update",
                        "toolCallId":format!("{attempt}:split"),"status":"completed","rawOutput":output}));
                }
            }
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_requests WHERE task_id='second' AND request_key='split-peer'",
                [], |row| row.get::<_, i64>(0))?, 1);
            Ok(())
        }).unwrap().blocking_recv().unwrap().unwrap();
    }

    fn exercise_live_streams_under_sqlite_lock(s: Streaming, file_backed: bool) {
        use sha2::{Digest, Sha256};
        use std::time::{Duration, Instant};

        const WAVES: usize = 8;
        const SESSIONS: [&str; 4] = ["display", "second", "third", "fourth"];
        const USER_TEXT: &str = "  owner message under the disk lock\n";
        let ex = s.executor();
        let credentials = s.additional_credentials();
        let peers = std::iter::once((&s.credential, "wire")).chain(
            credentials
                .iter()
                .map(|(credential, wire)| (credential, *wire)),
        );
        let paths = SESSIONS.map(|session| {
            let hash = Sha256::digest(format!("agent_message\0{session}").as_bytes());
            s.key
                .directory()
                .join("history-jsonl")
                .join(format!("{hash:x}.jsonl"))
        });
        let mut connection = rusqlite::Connection::open(s.key.database()).unwrap();
        let version = connection
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap();
        assert_eq!(version, 14);
        let blocker = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();

        let mut expected = SESSIONS.map(|_| String::new());
        for wave in 0..WAVES {
            for (index, (credential, wire)) in peers.clone().enumerate() {
                let chunk = format!(" {}:{wave}\n", SESSIONS[index]);
                expected[index].push_str(&chunk);
                coalesced_chunk(ex, credential, wire, chunk, None, None, None).unwrap();
            }
            if wave + 1 < WAVES {
                std::thread::sleep(Duration::from_millis(55));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let streams = paths.each_ref().map(|path| {
                let bytes = match std::fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(error) => panic!("{}: {error}", path.display()),
                };
                let mut count = 0;
                let mut text = String::new();
                for line in bytes.split_inclusive(|&byte| byte == b'\n') {
                    if !line.ends_with(b"\n") {
                        break;
                    }
                    let record: Value = serde_json::from_slice(line).unwrap();
                    text.push_str(record["body"].as_str().unwrap());
                    count += 1;
                }
                (count, text)
            });
            if streams
                .iter()
                .zip(&expected)
                .all(|((count, text), expected)| *count >= 2 && text == expected)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "incomplete file streams under the SQLite lock: {streams:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let blocker = if file_backed {
            Some(blocker)
        } else {
            let count = ex
                .read(|db| {
                    Ok(
                        db.query_row("SELECT count(*) FROM host_transcript", [], |row| {
                            row.get::<_, i64>(0)
                        })?,
                    )
                })
                .unwrap()
                .blocking_recv()
                .unwrap()
                .unwrap();
            assert_eq!(count, 0);
            blocker.rollback().unwrap();
            None
        };

        let check_streams = move |db: &rusqlite::Connection| -> CoreResult<()> {
            for (session, expected) in SESSIONS.into_iter().zip(&expected) {
                let mut stmt = db.prepare(
                    "SELECT seq,text FROM host_transcript
                     WHERE session_id=? AND kind='agent_message' ORDER BY seq",
                )?;
                let rows = stmt
                    .query_map([session], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                assert!(
                    !rows.is_empty() && (file_backed || rows.len() <= 2),
                    "{session}: {} rows",
                    rows.len()
                );
                let mut actual = String::new();
                for (index, (seq, raw)) in rows.into_iter().enumerate() {
                    assert_eq!(seq, index as i64, "{session}");
                    assert!(raw.starts_with(journal::stream::PREFIX), "{session}/{seq}");
                    actual.push_str(&journal::resolve(db, session, seq, "text", raw)?);
                }
                assert_eq!(&actual, expected, "{session}");
            }
            Ok(())
        };
        let check_on_writer = check_streams.clone();
        let written = ex
            .write(move |db| {
                check_on_writer(db)?;
                if file_backed {
                    let seq = db.query_row(
                        "SELECT max(seq)+1 FROM host_transcript WHERE session_id='display'",
                        [],
                        |row| row.get(0),
                    )?;
                    let body = journal::store_body(db, "display", seq, "text", USER_TEXT)?;
                    db.execute(
                        "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                         VALUES ('display',?,'user_message',?,?)",
                        (seq, body, cortex_core::now()),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), written)
                    .await
                    .expect("writer fence timed out")
                    .unwrap()
                    .unwrap();
                if file_backed {
                    let read = ex
                        .read(move |db| {
                            check_streams(db)?;
                            let (seq, raw) = db.query_row(
                                "SELECT seq,text FROM host_transcript
                                 WHERE session_id='display' AND kind='user_message'",
                                [],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )?;
                            journal::resolve(db, "display", seq, "text", raw)
                        })
                        .unwrap();
                    assert_eq!(
                        tokio::time::timeout(Duration::from_secs(3), read)
                            .await
                            .expect("reader timed out with the disk SQLite lock held")
                            .unwrap()
                            .unwrap(),
                        USER_TEXT
                    );
                }
            });
        if let Some(blocker) = blocker {
            blocker.rollback().unwrap();
        }
    }

    impl Streaming {
        fn new() -> Self {
            Self::with_executor(StoreExecutor::open)
        }

        fn with_executor(open: fn(ProjectKey) -> CoreResult<StoreExecutor>) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir().join(format!(
                "activity-stream-{}",
                crate::native_effects::identity().unwrap()
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
            let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
            let owner = TaskMachine::new(&store)
                .create("t", "stream", "owner")
                .unwrap();
            let credential = store
                .write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
                    let c = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
                    channels::bind_session_tx(db, &c, "wire")?;
                    db.execute("INSERT INTO acp_host_sessions(session_id,project_root,task_id,client_info,client_capabilities,mcp_servers,created_at)
                        VALUES ('display',?,'t','{\"name\":\"cortex-native\"}','{}','[]',?)", (root.to_str(), cortex_core::now()))?;
                    Ok(c)
                })
                .unwrap();
            drop(store);
            let executor = Some(Arc::new(open(key.clone()).unwrap()));
            Self {
                root,
                key,
                executor,
                credential,
            }
        }
        fn executor(&self) -> &Arc<StoreExecutor> {
            self.executor.as_ref().unwrap()
        }
        fn additional_credentials(&self) -> Vec<(Credential, &'static str)> {
            self.executor()
                .publication(|store| {
                    ["second", "third", "fourth"]
                        .into_iter()
                        .map(|task| {
                            let owner = TaskMachine::new(store).create(task, "stream", "owner")?;
                            let credential = store.write(|db| {
                                db.execute(
                                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                                    [task],
                                )?;
                                let credential =
                                    channels::issue_tx(db, task, &owner, Principal::Coordinator)?;
                                channels::bind_session_tx(db, &credential, task)?;
                                db.execute(
                                    "INSERT INTO acp_host_sessions VALUES (?,?,?,?,'{}','[]','now',NULL)",
                                    (task, store.key().root().to_str(), task, r#"{"name":"cortex-native"}"#),
                                )?;
                                Ok(credential)
                            })?;
                            Ok((credential, task))
                        })
                        .collect()
                })
                .unwrap()
                .blocking_recv()
                .unwrap()
                .unwrap()
        }
        async fn chunk(&self, text: &str) {
            let update = json!({"sessionId":"wire","update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":text}}});
            record(
                self.executor(),
                &self.credential,
                "wire",
                cortex_engine::environment::EngineKind::Claude,
                update,
            )
            .await
            .unwrap();
        }
        async fn tool(&self, call: &str) {
            let update = json!({"sessionId":"wire","update":{"sessionUpdate":"tool_call",
                "toolCallId":call,"title":"Read","status":"pending"}});
            record(
                self.executor(),
                &self.credential,
                "wire",
                cortex_engine::environment::EngineKind::Claude,
                update,
            )
            .await
            .unwrap();
        }
        /// Every display row, read by an ordinary writer job: deferred rows commit first.
        async fn rows(&self) -> Vec<(i64, String, Option<String>)> {
            self.executor()
                .write(|db| {
                    let rows = db
                        .prepare(
                            "SELECT seq,'text',text,message_id FROM host_transcript WHERE session_id='display'
                             UNION ALL
                             SELECT seq,'update',update_json,NULL FROM host_updates WHERE session_id='display'
                             ORDER BY seq",
                        )?
                        .query_map([], |r| {
                            Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows.into_iter()
                        .map(|(seq, kind, raw, message_id)| {
                            let body = journal::resolve(db, "display", seq, &kind, raw)?;
                            let text = if kind == "update" {
                                let update: Value = serde_json::from_str(&body)?;
                                update["toolCallId"]
                                    .as_str()
                                    .expect("tool call ID")
                                    .to_owned()
                            } else {
                                body
                            };
                            Ok((seq, text, message_id))
                        })
                        .collect()
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap()
        }
    }
    impl Drop for Streaming {
        fn drop(&mut self) {
            self.executor.take();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    #[tokio::test]
    async fn native_streamed_messages_and_the_first_steering_reply_are_history_changes() {
        let s = Streaming::new();
        let root = s.root.to_string_lossy().into_owned();
        s.executor().write(move |db| {
            db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)", [&root])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                VALUES ('draft','p','goal','execution','now')", [])?;
            db.execute("INSERT INTO workspace_executions VALUES ('execution','draft','t','display',1,1,'now')", [])?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        s.chunk("ordinary").await;
        // Commit the ordinary chunk separately. The writer may otherwise batch
        // it with the steering reply and coalesce their transcript invalidations.
        let rows = s.rows().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "ordinary");
        let reply = json!({"sessionId":"wire","update":{"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":"steered"}}});
        assert!(
            record_steering_reply(s.executor(), &s.credential, "wire", 1, &reply, None)
                .await
                .unwrap()
                .is_some()
        );
        let marks = s.executor().read(|db| {
            let count = db.query_row("SELECT count(*) FROM host_transcript WHERE session_id='display'", [], |row| row.get::<_,i64>(0))?;
            let paired = db.prepare("SELECT kind FROM workspace_outbox WHERE entity_id='execution' ORDER BY sequence")?
                .query_map([], |row| row.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
            Ok((count, paired))
        }).unwrap().await.unwrap().unwrap();
        assert_eq!(marks.0, 2);
        // The steering reply has a durable runtime receipt as well as a display insert.
        assert_eq!(marks.1, ["execution_history"; 3]);
    }

    /// Streamed chunks no longer commit one by one: they wait in deferred writes that
    /// commit together, still one row per chunk with the identity a chunk committed at
    /// once would get, and every later ordinary write (here a tool update) finds them
    /// committed and ordered before itself.
    #[tokio::test]
    async fn streamed_chunks_commit_deferred_in_order_before_the_next_update() {
        let s = Streaming::new();
        for _ in 0..200 {
            s.chunk("ab").await;
        }
        s.tool("read-1").await;
        s.chunk("after").await;
        let attempt: String = s
            .executor()
            .read(|db| {
                Ok(db.query_row("SELECT attempt_id FROM trusted_channels", [], |r| r.get(0))?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let rows = s.rows().await;
        let (body, tail) = rows.split_at(rows.len() - 2);
        // Consecutive chunks of one message share one row where they were still pending
        // together; whatever the batching, the text and the identity are the same.
        assert!(!body.is_empty() && body.len() < 200, "{} rows", body.len());
        let first = Some(format!("{attempt}:display:0"));
        for (seq, row) in body.iter().enumerate() {
            assert_eq!((row.0, &row.2), (seq as i64, &first));
        }
        assert_eq!(
            body.iter().map(|r| r.1.as_str()).collect::<String>(),
            "ab".repeat(200)
        );
        let call = body.len() as i64;
        assert_eq!(tail[0], (call, format!("{attempt}:read-1"), None));
        // A row after another update starts a new message, exactly as before.
        assert_eq!(
            tail[1],
            (
                call + 1,
                "after".into(),
                Some(format!("{attempt}:display:{}", call + 1))
            )
        );
    }
    /// A chunk after an update, a different message or another reply turn is never joined
    /// into the earlier row, and a chunk submitted after the writer took the earlier one
    /// is a row of its own.
    #[tokio::test]
    async fn coalescing_never_crosses_an_update_a_message_or_a_taken_job() {
        let s = Streaming::new();
        let msg = |text: &str, id: &str| {
            json!({"sessionId":"wire","update":{"sessionUpdate":"agent_message_chunk",
            "messageId":id,"content":{"type":"text","text":text}}})
        };
        let send = |update: Value| async {
            record(
                s.executor(),
                &s.credential,
                "wire",
                cortex_engine::environment::EngineKind::Claude,
                update,
            )
            .await
            .unwrap()
        };
        s.chunk("one ").await;
        s.chunk("two ").await;
        s.tool("c1").await;
        s.chunk("three").await;
        send(msg("m2 ", "m-a")).await;
        send(msg("again", "m-b")).await;
        tokio::time::sleep(cortex_core::store::executor::DEFER_WINDOW * 4).await;
        s.chunk("late").await;
        let texts: Vec<String> = s
            .rows()
            .await
            .into_iter()
            .filter(|r| !r.1.starts_with("xa_"))
            .map(|r| r.1)
            .collect();
        let joined = texts.concat();
        assert!(joined.contains("one two "), "{texts:?}");
        // The update sits between "two " and "three"; engine ids keep m-a and m-b apart.
        let at = |needle: &str| texts.iter().position(|t| t.contains(needle));
        assert!(
            at("one ") < at("three")
                && at("three") < at("m2 ")
                && at("m2 ") < at("again")
                && at("again") < at("late"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .all(|t| !(t.contains("two ") && t.contains("three"))),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .all(|t| !(t.contains("m2 ") && t.contains("again"))),
            "{texts:?}"
        );
    }
    /// A complete stream line survives a lost index commit. Recovery must
    /// restore the line before assigning the next sequence.
    #[tokio::test]
    async fn restart_recovers_stream_before_assigning_the_next_sequence() {
        let mut s = Streaming::new();
        s.chunk("committed ").await;
        let before = s.rows().await;
        assert_eq!(before.len(), 1);
        s.chunk("pending-a pending-b").await;
        let executor = s.executor.take().unwrap();
        tokio::task::spawn_blocking(move || drop(executor))
            .await
            .unwrap();
        // Simulate loss of the newest WAL entry after the JSONL sync.
        let key = s.key.clone();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        store
            .write(|db| {
                db.execute("DELETE FROM host_transcript WHERE seq>=1", [])?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let (state, rows): (String, i64) = store
            .read(|db| {
                Ok((
                    db.query_row(
                        "SELECT state FROM runtime_tasks WHERE task_id='t'",
                        [],
                        |r| r.get(0),
                    )?,
                    db.query_row("SELECT count(*) FROM host_transcript", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((state.as_str(), rows), ("PLANNING", 1));
        drop(store);
        s.executor = Some(Arc::new(StoreExecutor::open(key).unwrap()));
        s.chunk("after restart").await;
        let rows = s.rows().await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!((rows[0].0, rows[0].1.as_str()), (0, "committed "));
        assert_eq!((rows[1].0, rows[1].1.as_str()), (1, "pending-a pending-b"));
        assert_eq!((rows[2].0, rows[2].1.as_str()), (2, "after restart"));
        assert_eq!(rows[0].2, rows[1].2);
    }
    /// The settle event of a turn is an ordinary write: the turn's streamed text commits
    /// before it, so the next turn's first chunk starts a new message.
    #[tokio::test]
    async fn workspace_reply_boundary_follows_deferred_chunks_without_touching_acp_history() {
        let s = Streaming::new();
        let root = s.root.to_string_lossy().into_owned();
        s.executor().write(move |db| {
            db.execute("INSERT INTO acp_host_sessions(session_id,project_root,task_id,client_info,client_capabilities,mcp_servers,created_at)
                VALUES ('client',?,'t','{\"name\":\"cortex-rust-acp\"}','{}','[]',?)", (root, cortex_core::now()))?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        let turn = "bbbbbbbbbbbbbbbbbbbbbbbb";
        for text in ["Hello ", "world."] {
            record_in_turn(
                s.executor(), &s.credential, "wire", cortex_engine::environment::EngineKind::Claude,
                json!({"sessionId":"wire","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}),
                Some(turn),
            ).await.unwrap();
        }
        let channel = s.credential.channel_id.clone();
        s.executor().write(move |db| {
            lifecycle::event_tx(db, "t", "NATIVE_TURN_SETTLED", json!({"channel_id":channel,"stop_reason":"end_turn"}))?;
            close_reply_tx(db, "t", turn)?;
            let rows = db.prepare("SELECT session_id,seq,message_id,text FROM host_transcript ORDER BY session_id,seq")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let rows = rows
                .into_iter()
                .map(|(session, seq, message_id, raw)| {
                    let text = journal::resolve(db, &session, seq, "text", raw)?;
                    Ok((session, seq, message_id, text))
                })
                .collect::<CoreResult<Vec<_>>>()?;
            // The two chunks may share one row or be two: the text and identities are the same.
            let of = |session: &str| rows.iter().filter(|r| r.0 == session).collect::<Vec<_>>();
            let (display, client) = (of("display"), of("client"));
            assert_eq!(display.iter().map(|r| r.3.as_str()).collect::<String>(), "Hello world.");
            assert_eq!(client.iter().map(|r| r.3.as_str()).collect::<String>(), "Hello world.");
            assert!(client.iter().all(|r| !r.2.contains(turn)));
            assert!(display.iter().all(|r| r.2.contains(turn) && r.2 == display[0].2));
            let (session, seq, raw): (String, i64, String) = db.query_row(
                "SELECT session_id,seq,update_json FROM host_updates
                 WHERE json_extract(update_json,'$.sessionUpdate')='workspace_reply_closed'",
                [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            let marker: Value =
                serde_json::from_str(&journal::resolve(db, &session, seq, "update", raw)?)?;
            assert_eq!(
                (session.as_str(), seq, marker["replyTurn"].as_str()),
                ("display", display.len() as i64, Some(turn))
            );
            Ok(())
        }).unwrap().await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_settled_turn_ends_the_streamed_message_and_its_text_commits_first() {
        assert_settled_turn_ends_streamed_message(Streaming::new()).await;
        assert_settled_turn_ends_streamed_message(Streaming::with_executor(
            StoreExecutor::open_workspace,
        ))
        .await;
    }

    async fn assert_settled_turn_ends_streamed_message(s: Streaming) {
        s.chunk("first ").await;
        s.chunk("turn").await;
        let channel = s.credential.channel_id.clone();
        s.executor()
            .write(move |db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_TURN_SETTLED",
                    json!({"channel_id":channel,"stop_reason":"end_turn"}),
                )?;
                // Committed in this very transaction's view: the turn's text came first.
                Ok(transcript_texts(db, Some("display"))?.concat())
            })
            .unwrap()
            .await
            .unwrap()
            .map(|text| assert_eq!(text, "first turn"))
            .unwrap();
        s.chunk("second").await;
        let rows = s.rows().await;
        let last = rows.len() - 1;
        assert!(rows.len() >= 2, "{rows:?}");
        assert!(
            rows[..last].iter().all(|r| r.2 == rows[0].2),
            "one message within the turn"
        );
        assert_eq!(
            rows[..last]
                .iter()
                .map(|r| r.1.as_str())
                .collect::<String>(),
            "first turn"
        );
        assert_ne!(
            rows[last - 1].2,
            rows[last].2,
            "a new turn starts a new message"
        );
        assert_eq!(rows[last].1, "second");
    }
    /// Deferred text commits on its own within the window, and on executor shutdown.
    /// Only a process killed inside the window loses it (display text only).
    #[tokio::test]
    async fn claude_mcp_failure_retains_typed_machine_activity() {
        use cortex_engine::environment::EngineKind;
        let f = Streaming::new();
        let raw = json!({"sessionId":"wire","update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Run /mcp for the error."},
            "_meta":{"claudeCode":{"kind":"mcpServerStatus","server":"fixture","status":"failed"}}
        }});
        let convert = crate::native_sessions::normalize_mcp_notice;
        let codex = convert(raw.clone(), EngineKind::Codex, "ru").unwrap();
        assert_eq!(codex["update"]["sessionUpdate"], "agent_message_chunk");
        let mut invalid = raw.clone();
        invalid["update"]["_meta"]["claudeCode"]["server"] = json!("name with private content");
        assert!(convert(invalid, EngineKind::Claude, "ru").is_none());
        let safe = convert(raw, EngineKind::Claude, "ru").unwrap();
        assert!(!safe.to_string().contains("/mcp"));
        record(
            f.executor(),
            &f.credential,
            "wire",
            EngineKind::Claude,
            safe,
        )
        .await
        .unwrap();
        f.executor()
            .write(|db| {
                let count: i64 =
                    db.query_row("SELECT count(*) FROM host_transcript", [], |r| r.get(0))?;
                assert_eq!(count, 0);
                let (seq, raw): (i64, String) = db.query_row(
                    "SELECT seq,update_json FROM host_updates WHERE session_id='display'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let body = journal::resolve(db, "display", seq, "update", raw.clone())?;
                let update: Value = serde_json::from_str(&body)?;
                assert_eq!(update["sessionUpdate"], "tool_call");
                assert_eq!(
                    update["_meta"]["cortexMcpServerStatus"],
                    json!({"server":"fixture","status":"failed"})
                );
                assert!(update["toolCallId"]
                    .as_str()
                    .unwrap()
                    .ends_with(":mcp-server-status:fixture"));
                let (text, status) =
                    cortex_core::projections::tool_step(db, "display", seq, &raw)?.unwrap();
                assert_eq!(status.as_deref(), Some("failed"));
                assert!(text.contains("Не удалось запустить сервер MCP"), "{text}");
                assert!(text.contains("mcpServerStatus"), "{text}");
                assert!(!text.contains("/mcp"), "{text}");
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn command_wait_activity_distinguishes_tool_success_from_command_outcome() {
        let prior = json!({"title":"worker: mcp__cortex__command_wait"});
        for (state, complete, failure, exit_code) in [
            ("exited", true, None, Some(7)),
            ("incomplete", false, Some("process_signalled"), None),
            ("incomplete", false, Some("owner_stopped"), None),
            ("incomplete", false, Some("runtime_stopped"), None),
            ("incomplete", false, Some("authority_changed"), None),
            ("incomplete", false, Some("execution_policy_changed"), None),
            ("incomplete", false, Some("authority_lease_lost"), None),
            ("incomplete", false, Some("stop_origin_unknown"), None),
        ] {
            let body = json!({"state":state,"tool_call_ref":"native-command:fixture",
                "operation":"outside_command","settled":true,"complete":complete,
                "exit_code":exit_code,"failure":failure});
            let mut update = json!({"sessionUpdate":"tool_call_update","toolCallId":"wait",
                "status":"failed","rawOutput":{"isError":false,"structuredContent":body}});
            let project = |update: &Value, prior: &Value| {
                let Some(Display::Update(row)) = display(
                    &json!({"sessionId":"wire","update":update}),
                    "wire",
                    "attempt",
                    "worker",
                    prior,
                )
                .unwrap() else {
                    panic!("missing tool row")
                };
                row
            };
            let row = project(&update, &prior);
            assert_eq!(row["status"], "completed");
            assert!(row["_meta"]["cortexToolFailure"].is_null());
            assert!(row["failure"].is_null());
            assert!(row["rawOutput"].as_str().unwrap().contains(state));
            let shell = project(
                &update,
                &json!({"title":"worker: mcp__cortex__command_run"}),
            );
            assert_eq!(shell["status"], "failed");
            if let Some(code) = failure {
                assert_eq!(shell["_meta"]["cortexToolFailure"]["code"], code);
                assert!(shell["failure"]
                    .as_str()
                    .unwrap()
                    .contains("retained output"));
            } else {
                assert_eq!(
                    shell["_meta"]["cortexToolFailure"]["code"],
                    "command_exit_nonzero"
                );
            }
            update["rawOutput"]["isError"] = json!(true);
            assert_eq!(project(&update, &prior)["status"], "failed");
            update["rawOutput"]
                .as_object_mut()
                .unwrap()
                .remove("isError");
            assert_eq!(project(&update, &prior)["status"], "failed");
        }
    }

    #[test]
    fn command_wait_does_not_attribute_adapter_cancellation_to_owner() {
        let update = json!({"sessionUpdate":"tool_call_update","toolCallId":"wait",
            "status":"failed","rawOutput":{"error":{"message":"user cancelled MCP tool call"}}});
        let prior = json!({"title":"worker: mcp.cortex.command_wait"});
        let Some(Display::Update(row)) = display(
            &json!({"sessionId":"wire","update":update}),
            "wire",
            "attempt",
            "worker",
            &prior,
        )
        .unwrap() else {
            panic!("missing command wait display update");
        };
        assert_eq!(row["status"], "failed");
        assert_eq!(
            row["_meta"]["cortexToolFailure"]["code"],
            "command_wait_interrupted"
        );
        assert!(row["failure"]
            .as_str()
            .unwrap()
            .contains("Retry the identical wait"));
    }

    #[tokio::test]
    async fn failed_tool_activity_keeps_code_and_exact_producer_binding() {
        use cortex_engine::environment::EngineKind;
        let f = Streaming::new();
        let reply = json!({"code":"unknown_command_ref"}).to_string();
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"edit","title":"Edit","kind":"edit","status":"pending"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"edit","status":"failed"}),
            json!({"sessionUpdate":"tool_call","toolCallId":"wait","title":"mcp__cortex__command_wait","status":"pending"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"wait","status":"failed",
                "content":[{"type":"content","content":{"type":"text","text":format!("```\n{reply}\n```")}}]}),
        ] {
            record(
                f.executor(),
                &f.credential,
                "wire",
                EngineKind::Claude,
                json!({"sessionId":"wire","update":update}),
            )
            .await
            .unwrap();
        }
        settle(&f).await;
        f.executor()
            .read(|db| {
                let rows = display_updates(db, Some("failed"))?;
                assert_eq!(rows.len(), 2);
                for (row, (code, reason)) in rows.iter().zip([
                    ("native_edit_failed", "engine_reported_failure_without_code"),
                    ("unknown_command_ref", "tool_reported_code"),
                ]) {
                    assert_eq!(
                        row["_meta"]["cortexToolFailure"],
                        json!({"code":code,"reason":reason,
                    "role":"orchestrator","engine":EngineKind::Claude.name(),"exit_code":null})
                    );
                }
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }

    // The pinned Codex ACP reporter emits item/started as a marked tool_call.
    // ToolCallReports drops unchanged fields from the completed report.
    fn codex_mcp_item(id: &str, server: &str, tool: &str, args: &Value) -> Value {
        json!({"sessionUpdate":"tool_call","toolCallId":id,"kind":"execute","status":"in_progress",
            "title":format!("mcp.{server}.{tool}"),"_meta":{"is_mcp_tool_call":true},
            "rawInput":{"server":server,"tool":tool,"arguments":args}})
    }

    fn codex_mcp_end(start: &Value, status: &str, result: Value, error: Value) -> Value {
        json!({"sessionUpdate":"tool_call_update","toolCallId":start["toolCallId"],"status":status,
            "rawInput":start["rawInput"],"rawOutput":{"result":result,"error":error}})
    }

    async fn record_codex_mcp(f: &Streaming, update: Value) {
        record(
            f.executor(),
            &f.credential,
            "wire",
            cortex_engine::environment::EngineKind::Codex,
            json!({"sessionId":"wire","update":update}),
        )
        .await
        .unwrap();
    }

    /// Display rows are deferred writes: an ordinary writer job runs after them and
    /// returns once they are committed, which a reader-pool read alone does not wait for.
    async fn settle(f: &Streaming) {
        f.executor()
            .write(|_| Ok(()))
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }
    fn display_updates(db: &rusqlite::Connection, status: Option<&str>) -> CoreResult<Vec<Value>> {
        let rows = db
            .prepare(
                "SELECT seq,update_json FROM host_updates
                 WHERE session_id='display' AND (?1 IS NULL OR json_extract(update_json,'$.status')=?1)
                 ORDER BY seq",
            )?
            .query_map([status], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(seq, raw)| {
                let body = journal::resolve(db, "display", seq, "update", raw)?;
                Ok(serde_json::from_str(&body)?)
            })
            .collect()
    }

    async fn recorded_mcp_rows(f: &Streaming) -> Vec<Value> {
        settle(f).await;
        f.executor()
            .read(|db| display_updates(db, None))
            .unwrap()
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn opencode_gateway_records_only_typed_inner_result_refusals() {
        use cortex_engine::environment::EngineKind::{Codex, OpenCode};
        let f = Streaming::new();
        let refusal = json!({"isError":true,"structuredContent":{
            "code":"review_file_coverage_required","recorded":false,"private":"SECRET BODY"}});
        for (engine, name, reply) in [
            (OpenCode, "result_submit", refusal.clone()),
            (Codex, "result_submit", refusal.clone()),
            (OpenCode, "other", refusal),
            (OpenCode, "result_submit", json!({"isError":false,"structuredContent":{"code":"review_file_coverage_required","recorded":false}})),
            (OpenCode, "result_submit", json!({"isError":true,"content":[{"text":"review_file_coverage_required"}]})),
        ] {
            record_project_reads(f.executor(), &f.credential, "wire", engine, name, &reply).await;
        }
        record(f.executor(), &f.credential, "wire", OpenCode, json!({"sessionId":"wire","update":{
            "sessionUpdate":"tool_call","toolCallId":"wrapper","kind":"execute",
            "title":"execute","status":"completed","rawOutput":"review_file_coverage_required"
        }})).await.unwrap();
        let rows = recorded_mcp_rows(&f).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["status"], "failed");
        assert_eq!(rows[0]["_meta"]["cortexToolFailure"]["code"], "review_file_coverage_required");
        assert!(!rows[0].to_string().contains("SECRET BODY"));
        assert_eq!(rows[1]["status"], "completed");
        assert!(rows[1]["_meta"]["cortexToolFailure"].is_null());
    }

    #[tokio::test]
    async fn opencode_project_read_rows_use_only_successful_runtime_paths() {
        use cortex_engine::environment::EngineKind::{Claude, Codex, OpenCode};
        let f = Streaming::new();
        let direct = json!({"isError":false,"structuredContent":{
            "path":"src/computed.rs","content":"PRIVATE BODY"}});
        for engine in [Claude, Codex, OpenCode] {
            record_project_reads(
                f.executor(),
                &f.credential,
                "wire",
                engine,
                "project_read",
                &direct,
            )
            .await;
        }
        for reply in [
            json!({"isError":true,"structuredContent":{"path":"denied"}}),
            json!({"isError":false,"structuredContent":{"path":"missing","exists":false}}),
            json!({"isError":false,"structuredContent":{}}),
            json!({"isError":false,"structuredContent":{"path":" . "}}),
        ] {
            record_project_reads(
                f.executor(),
                &f.credential,
                "wire",
                OpenCode,
                "project_read",
                &reply,
            )
            .await;
        }
        let batch = json!({"isError":true,"structuredContent":{"results":[
            {"tool":"project_read","status":"ok","result":{"path":"src/b.rs","text":"PRIVATE BODY"}},
            {"tool":"project_read","status":"ok","result":{"path":"src/b.rs"}},
            {"tool":"project_read","status":"ok","result":{"path":"../outside"}},
            {"tool":"project_read","status":"ok","result":{"path":"/absolute"}},
            {"tool":"project_read","status":"error","result":{"path":"error"}},
            {"tool":"project_read","status":"deferred","result":{"path":"deferred"}},
            {"tool":"read_source","status":"ok","result":{"path":"foreign"}},
            {"tool":"project_read","status":"ok","result":{"path":"src/c.rs"}}
        ]}});
        record_project_reads(
            f.executor(),
            &f.credential,
            "wire",
            OpenCode,
            "read_batch",
            &batch,
        )
        .await;
        let rows = recorded_mcp_rows(&f).await;
        assert_eq!(rows.len(), 3);
        for (row, path) in rows.iter().zip(["src/computed.rs", "src/b.rs", "src/c.rs"]) {
            assert_eq!(row["rawInput"], json!({"path":path}));
            assert_eq!(row["kind"], "read");
            assert_eq!(row["status"], "completed");
            assert!(!row.to_string().contains("PRIVATE BODY"));
            assert!(row["toolCallId"]
                .as_str()
                .unwrap()
                .contains(":gateway-read:"));
        }
        assert_ne!(rows[1]["toolCallId"], rows[2]["toolCallId"]);
        f.executor()
            .read(|db| {
                let attempt: String = db.query_row(
                    "SELECT attempt_id FROM delegation_provisioning WHERE engine_session_ref='wire'",
                    [],
                    |row| row.get(0),
                )?;
                let (seq, raw): (i64, String) = db.query_row(
                    "SELECT seq,update_json FROM host_updates WHERE session_id='display' ORDER BY seq LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let (text, status) =
                    cortex_core::projections::tool_step(db, "display", seq, &raw)?.unwrap();
                let step: Value = serde_json::from_str(text.strip_prefix("Workspace step: ").unwrap())?;
                assert_eq!(status.as_deref(), Some("completed"));
                assert_eq!(step["path"], "src/computed.rs");
                assert!(step["callId"].as_str().unwrap().starts_with(&format!("{attempt}:gateway-read:")));
                assert!(step.get("output").is_none());
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn opencode_wrappers_leave_project_reads_to_gateway_rows() {
        let f = Streaming::new();
        let params = json!({"sessionId":"wire","update":{
            "sessionUpdate":"tool_call","kind":"other","title":"execute","toolCallId":"wrapper",
            "rawInput":{"code":"await tools.cortex.project_read({path:'literal'}); await tools.cortex.project_read({path:file}); await tools.cortex.project_search({query:'needle'});"}
        }});
        record(
            f.executor(),
            &f.credential,
            "wire",
            cortex_engine::environment::EngineKind::OpenCode,
            params,
        )
        .await
        .unwrap();
        let rows = recorded_mcp_rows(&f).await;
        let calls = cortex_core::projections::code_mode_calls_for_update(&rows[0]);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["tool"], "project_search");
    }

    fn validation_message(tool: &str, data: &Value) -> Value {
        wrapped_validation_message(tool, "invalid_arguments", data)
    }

    fn wrapped_validation_message(tool: &str, message: &str, data: &Value) -> Value {
        json!({"message": format!(
            "tool call error: tool call failed for `cortex/{tool}`\n\nCaused by:\n    Mcp error: -32602: {message}({data})"
        )})
    }

    #[test]
    fn codex_worker_submission_requires_exact_validation_and_transport_binding() {
        let binding = DisplayBinding {
            task: "task".into(),
            attempt: "worker".into(),
            role: "worker-general".into(),
            stage: Some("execution".into()),
        };
        let project = |update: &Value, prior: &Value| {
            let Some(Display::Update(mut safe)) =
                prepare_display(&json!({"sessionId":"wire","update":update}), "wire").unwrap()
            else {
                panic!("expected display update")
            };
            finish_display(
                &binding,
                update,
                &mut safe,
                prior,
                cortex_engine::environment::EngineKind::Codex,
            );
            safe
        };
        let tool = "result_submit";
        let mut args = json!({"report":"Report","summary":"Summary","request_key":"fixture",
            "objective_status":"complete","checks":[{"name":"test","outcome":"passed",
                "expected_exit_code":256}]});
        for (field, reason, bytes) in [
            (
                "arguments.checks[0].expected_exit_code",
                "number_out_of_bounds",
                442,
            ),
            ("arguments.checks", "missing_required_field", 402),
        ] {
            let start = codex_mcp_item("check", "cortex", tool, &args);
            let prior = prior_fields(&project(&start, &json!({})));
            let message = invalid_field_message(field, reason);
            let error = wrapped_validation_message(
                tool,
                &message,
                &json!({
                    "code":"invalid_arguments","field":field,"hint":VALIDATION_HINT,"reason":reason
                }),
            );
            assert_eq!(error["message"].as_str().unwrap().len(), bytes);
            let mut end = codex_mcp_end(&start, "failed", Value::Null, error);
            let mut delta = end.clone();
            delta.as_object_mut().unwrap().remove("rawInput");
            let row = project(&delta, &prior);
            assert_eq!(row["_meta"]["cortexToolFailure"]["field"], field);
            for omitted in [false, true] {
                if omitted {
                    end["rawOutput"].as_object_mut().unwrap().remove("result");
                }
                let row = project(&end, &prior);
                let failure = &row["_meta"]["cortexToolFailure"];
                assert_eq!(failure["code"], "invalid_arguments");
                assert_eq!(failure["field"], field);
                assert_eq!(failure["validation_reason"], reason);
                assert_eq!(row["failure"], message);
                assert!(row.get("rawOutput").is_none());
            }
            for case in ["changed", "content", "extra", "wrong"] {
                let mut bad = end.clone();
                match case {
                    "changed" => bad["rawInput"]["arguments"]["summary"] = json!("changed"),
                    "content" => bad["content"] = json!([{"type":"text","text":"other"}]),
                    "extra" => bad["rawOutput"]["extra"] = json!(true),
                    _ => bad["rawOutput"]["error"]["message"] = json!(message),
                }
                let row = project(&bad, &prior);
                assert_eq!(
                    row["_meta"]["cortexToolFailure"]["code"],
                    "cortex_tool_failed"
                );
            }
            args.as_object_mut().unwrap().remove("checks");
        }
    }

    #[test]
    fn validation_activity_requires_the_exact_message_and_data_in_both_formats() {
        let args = json!({"path":"README.md","limit":2001});
        let data = json!({"code":"invalid_arguments","field":"arguments.limit",
            "reason":"number_out_of_bounds","hint":VALIDATION_HINT});
        let current = invalid_field_message("arguments.limit", "number_out_of_bounds");
        let wrong = invalid_field_message("arguments.path", "number_out_of_bounds");
        let parse = |error: &Value| {
            validated_rpc_field(error, "project_read", &args, "orchestrator", None)
        };
        for (message, valid) in [
            ("invalid_arguments", true),
            (current.as_str(), true),
            (wrong.as_str(), false),
        ] {
            for error in [
                json!({"code":-32602,"message":message,"data":data}),
                wrapped_validation_message("project_read", message, &data),
            ] {
                assert_eq!(
                    parse(&error),
                    valid.then(|| (Some("arguments.limit".to_owned()), "number_out_of_bounds"))
                );
            }
        }
    }

    struct ActivityGateway {
        executor: Arc<StoreExecutor>,
    }

    impl cortex_engine::gateway::GatewayCore for ActivityGateway {
        fn authenticate<'a>(
            &'a self,
            credentials: &'a cortex_engine::gateway::Credentials,
        ) -> cortex_engine::FutureResult<'a, cortex_engine::gateway::Channel> {
            Box::pin(async move {
                let (id, secret) = (
                    credentials.channel_id.clone(),
                    credentials.secret().to_owned(),
                );
                let i = self
                    .executor
                    .read(move |db| channels::authenticate(db, &id, &secret, true))
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                Ok(cortex_engine::gateway::Channel {
                    task: i.task,
                    attempt: i.attempt,
                    owner_epoch: i.epoch as u64,
                    principal: i.principal,
                    role: i.role,
                    profile: i.profile,
                    stage: i.stage,
                })
            })
        }

        fn execute<'a>(
            &'a self,
            _: &'a cortex_engine::gateway::Credentials,
            _: &'a cortex_engine::gateway::Channel,
            name: &'a str,
            _: Value,
            _: Value,
        ) -> cortex_engine::FutureResult<'a, Value> {
            Box::pin(async move {
                assert_eq!(
                    name, "project_read",
                    "invalid inputs must not execute a handler"
                );
                Ok(json!({"isError":false,"content":[{"type":"text","text":"fixture success"}]}))
            })
        }
    }

    #[tokio::test]
    async fn codex_activity_resolves_an_unchanged_input_only_from_one_complete_start() {
        let f = Streaming::new();
        let tool = "plan_submit";
        let tools = cortex_engine::schema::catalogue("coordinator", None, None).unwrap();
        let plan = tools.iter().find(|t| t["name"] == tool).unwrap();
        let mut args = plan["inputSchema"]["examples"][0].clone();
        args["plan"]["tasks"][0]["role"] = json!("technical-writer");
        let field = "arguments.plan.tasks[0].role";
        let reason = "invalid_enum";
        let error = wrapped_validation_message(
            tool,
            &invalid_field_message(field, reason),
            &json!({"code":"invalid_arguments","field":field,"hint":VALIDATION_HINT,"reason":reason}),
        );
        for id in ["bound", "duplicate", "changed", "redacted", "null"] {
            let mut start = codex_mcp_item(id, "cortex", tool, &args);
            if id == "redacted" {
                start["rawInput"]["arguments"]["plan"]["tasks"][0]["objective"] =
                    json!("OPENAI_API_KEY=sk-qa0123456789abcdefghijklmnop");
            }
            record_codex_mcp(&f, start.clone()).await;
            if id == "duplicate" {
                record_codex_mcp(&f, start.clone()).await;
            }
            if id == "changed" {
                let mut progress = codex_mcp_end(&start, "in_progress", Value::Null, Value::Null);
                progress["rawInput"]["arguments"]["request_key"] = json!("changed");
                record_codex_mcp(&f, progress).await;
            }
            let mut end = codex_mcp_end(&start, "failed", Value::Null, error.clone());
            end.as_object_mut().unwrap().remove("rawInput");
            if id == "null" {
                end["rawInput"] = Value::Null;
            }
            record_codex_mcp(&f, end).await;
        }
        let rows = recorded_mcp_rows(&f).await;
        let failed: Vec<_> = rows
            .iter()
            .filter(|row| row["status"] == "failed")
            .collect();
        assert_eq!(failed.len(), 5);
        let meta = &failed[0]["_meta"]["cortexToolFailure"];
        assert_eq!(meta["code"], "invalid_arguments");
        assert_eq!(meta["field"], field);
        assert_eq!(meta["validation_reason"], reason);
        for row in &failed[1..] {
            assert_eq!(
                row["_meta"]["cortexToolFailure"]["code"],
                "cortex_tool_failed"
            );
        }
    }

    #[tokio::test]
    async fn codex_activity_retains_gateway_validation_fields() {
        use cortex_engine::gateway::{Credentials, Gateway};
        let f = Streaming::new();
        let gateway = Gateway::new(
            Arc::new(ActivityGateway {
                executor: f.executor().clone(),
            }),
            Credentials::new(
                f.credential.channel_id.clone(),
                f.root.clone(),
                f.credential.secret().to_owned(),
            )
            .unwrap(),
        );
        let cases = [
            (
                "missing",
                "project_git",
                json!({"kind":"status"}),
                true,
                "arguments.request_key",
                "missing_required_field",
            ),
            (
                "range",
                "project_read",
                json!({"path":"README.md","limit":2001}),
                true,
                "arguments.limit",
                "number_out_of_bounds",
            ),
            (
                "structured",
                "project_read",
                json!({"path":"README.md","limit":0}),
                false,
                "arguments.limit",
                "number_out_of_bounds",
            ),
            (
                "unknown",
                "project_read",
                json!({"path":"README.md","fixture_unknown_property":true}),
                true,
                "arguments.fixture_unknown_property",
                "unexpected_property",
            ),
        ];
        for (i, tool, args, wrap, field, reason) in &cases {
            let rpc = gateway
                .handle(json!({"jsonrpc":"2.0","id":i,"method":"tools/call",
                "params":{"name":tool,"arguments":args}}))
                .await
                .unwrap();
            assert!(rpc.get("result").is_none());
            assert_eq!(rpc["error"]["code"], -32602);
            assert_eq!(
                rpc["error"]["data"],
                json!({
                    "code":"invalid_arguments","field":field,"reason":reason,"hint":VALIDATION_HINT
                })
            );
            let message = rpc["error"]["message"].as_str().unwrap();
            assert!(message.contains(*field) && message.contains(*reason));
            let error = if *wrap {
                wrapped_validation_message(tool, message, &rpc["error"]["data"])
            } else {
                rpc["error"].clone()
            };
            let start = codex_mcp_item(i, "cortex", tool, args);
            record_codex_mcp(&f, start.clone()).await;
            record_codex_mcp(&f, codex_mcp_end(&start, "failed", Value::Null, error)).await;
        }
        let rpc = gateway
            .handle(json!({"jsonrpc":"2.0","id":"success","method":"tools/call",
            "params":{"name":"project_read","arguments":{"path":"README.md","limit":1}}}))
            .await
            .unwrap();
        assert_eq!(rpc["result"]["isError"], false);
        let start = codex_mcp_item(
            "success",
            "cortex",
            "project_read",
            &json!({"path":"README.md","limit":1}),
        );
        record_codex_mcp(&f, start.clone()).await;
        record_codex_mcp(
            &f,
            codex_mcp_end(&start, "completed", rpc["result"].clone(), Value::Null),
        )
        .await;

        let rows = recorded_mcp_rows(&f).await;
        for (row, (_, tool, _, _, field, reason)) in rows.iter().skip(1).step_by(2).zip(cases) {
            assert_eq!(row["status"], "failed");
            let failure = &row["_meta"]["cortexToolFailure"];
            assert_eq!(failure["code"], "invalid_arguments");
            assert_eq!(failure["tool"], tool);
            if reason == "unexpected_property" {
                assert!(failure.get("field").is_none());
                assert_eq!(row["failure"], VALIDATION_HINT);
            } else {
                assert_eq!(failure["field"], field);
                assert_eq!(row["failure"], invalid_field_message(field, reason));
            }
            assert_eq!(failure["validation_reason"], reason);
            assert!(row.get("rawOutput").is_none());
        }
        let success = rows.last().unwrap();
        assert_eq!(success["status"], "completed");
        assert!(success["_meta"]["cortexToolFailure"].is_null());
        assert_eq!(success["rawOutput"], "fixture success");
    }

    #[tokio::test]
    async fn codex_activity_binds_gateway_refusals_only_to_their_transport_error() {
        let f = Streaming::new();
        let tool = "result_submit";
        let error = |code: &str| {
            let hint = cortex_engine::gateway::refusal_hint(code);
            let data = json!({"code":code,"retryable":false,"hint":hint});
            json!({"message": format!(
                "tool call error: tool call failed for `cortex/{tool}`\n\nCaused by:\n    Mcp error: -32001: authority_refused: {code}: {hint}({data})"
            )})
        };
        let code = "publication_language_mismatch";
        for id in [
            "bound",
            "unknown",
            "changed",
            "content",
            "extra",
            "sensitive",
        ] {
            let start = codex_mcp_item(id, "cortex", tool, &json!({"request_key":"original"}));
            record_codex_mcp(&f, start.clone()).await;
            let mut end = codex_mcp_end(&start, "failed", Value::Null, error(code));
            match id {
                "unknown" => end["rawOutput"]["error"] = error("unknown_fixture"),
                "changed" => end["rawInput"]["arguments"]["request_key"] = json!("changed"),
                "content" => {
                    end["rawOutput"] = json!({"error":null,
                        "result":{"content":[{"type":"text","text":error(code)["message"]}]}});
                }
                "extra" => end["rawOutput"]["error"]["extra"] = json!(true),
                "sensitive" => end["rawOutput"]["error"] = error("credential_in_publication"),
                _ => {}
            }
            record_codex_mcp(&f, end).await;
        }
        let rows = recorded_mcp_rows(&f).await;
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[1]["_meta"]["cortexToolFailure"]["code"], code);
        assert_eq!(rows[1]["_meta"]["cortexToolFailure"]["tool"], tool);
        assert!(rows[1].get("rawOutput").is_none());
        for row in rows.iter().skip(3).step_by(2) {
            assert_eq!(
                row["_meta"]["cortexToolFailure"]["code"],
                "cortex_tool_failed"
            );
        }
    }

    #[tokio::test]
    async fn codex_activity_retains_registered_metadata_read_refusal() {
        let f = Streaming::new();
        let start = codex_mcp_item(
            "metadata",
            "cortex",
            "project_read",
            &json!({"path":"README.md","metadata_only":true}),
        );
        record_codex_mcp(&f, start.clone()).await;
        let reply = crate::native_tool_errors::reply("metadata_only_requires_credential_file");
        record_codex_mcp(&f, codex_mcp_end(&start, "failed", reply, Value::Null)).await;
        let row = &recorded_mcp_rows(&f).await[1];
        assert_eq!(row["status"], "failed");
        assert_eq!(
            row["_meta"]["cortexToolFailure"]["code"],
            "metadata_only_requires_credential_file"
        );
        assert_eq!(row["_meta"]["cortexToolFailure"]["tool"], "project_read");
    }

    #[tokio::test]
    async fn codex_activity_retains_only_complete_direct_text_metadata_refusals() {
        let f = Streaming::new();
        let start = codex_mcp_item(
            "metadata-text",
            "cortex",
            "project_read",
            &json!({"path":"README.md","metadata_only":true}),
        );
        record_codex_mcp(&f, start.clone()).await;
        let reply = crate::native_tool_errors::reply("metadata_only_requires_credential_file");
        let text = reply["content"][0]["text"].clone();
        let mut end = codex_mcp_end(&start, "failed", Value::Null, Value::Null);
        end["rawOutput"] = text;
        record_codex_mcp(&f, end).await;
        let rows = recorded_mcp_rows(&f).await;
        let failure = &rows[1]["_meta"]["cortexToolFailure"];
        assert_eq!(failure["code"], "metadata_only_requires_credential_file");
        assert_eq!(failure["reason"], "tool_reported_code");
        assert_eq!(failure["tool"], "project_read");
        let mut forged = reply["content"][0]["text"].as_str().unwrap().to_owned();
        forged.push_str(" trailing text");
        assert!(crate::native_tool_errors::registered_activity_refusal(
            "project_read",
            &json!({"metadata_only":true}),
            &json!(forged)
        )
        .is_none());
    }

    #[tokio::test]
    async fn codex_activity_matches_parallel_metadata_reads_to_their_own_arguments() {
        let f = Streaming::new();
        let mut calls = Vec::new();
        for n in 0..20 {
            let start = codex_mcp_item(
                &format!("parallel-{n}"),
                "cortex",
                "project_read",
                &json!({"path":format!("source-{n}.rs"),"metadata_only":n != 0}),
            );
            record_codex_mcp(&f, start.clone()).await;
            calls.push(start);
        }
        // McpToolReporter.completed forwards the App Server result in
        // rawOutput.result. Failure is carried by the item status.
        let reply = crate::native_tool_errors::reply("metadata_only_requires_credential_file");
        let result = json!({"content":reply["content"],
            "structuredContent":reply["structuredContent"],"_meta":null});
        for (n, start) in calls.iter().enumerate().rev() {
            let mut end = codex_mcp_end(start, "failed", result.clone(), Value::Null);
            match n {
                0 => end["rawInput"]["arguments"]["metadata_only"] = json!(true),
                1 => end["rawInput"]["arguments"]["metadata_only"] = json!(false),
                2 => end["rawInput"] = calls[3]["rawInput"].clone(),
                _ => {}
            }
            record_codex_mcp(&f, end).await;
        }
        let rows = recorded_mcp_rows(&f).await;
        assert_eq!(rows.len(), 40);
        for (n, row) in rows[20..].iter().rev().enumerate() {
            let failure = &row["_meta"]["cortexToolFailure"];
            if n < 3 {
                assert_eq!(failure["code"], "cortex_tool_failed");
                assert!(failure.get("tool").is_none());
            } else {
                assert_eq!(failure["code"], "metadata_only_requires_credential_file");
                assert_eq!(failure["tool"], "project_read");
                assert_eq!(failure["reason"], "tool_reported_code");
            }
        }
    }

    #[test]
    fn codebase_abort_activity_retains_the_normalized_stage_and_status() {
        let body = json!({"status":"index_bootstrap_aborted","stage":"before_publication",
            "previous_index_available":false,"project":"local","hint":"use direct project reads",
            "cause":"semantic_manifest_failed","path":"/private/fixture"});
        let update = json!({"rawOutput":{"result":{"isError":true,"content":[
            {"type":"text","text":body.to_string()}
        ]}}});
        assert_eq!(
            codebase_index_abort(&update, Some("mcp.codebase-memory-mcp.index_repository"))
                .unwrap(),
            json!({"code":"index_bootstrap_aborted","reason":"code_index_bootstrap_aborted_before_publication",
                "stage":"before_publication","tool":"index_repository",
                "previous_index_available":false,"cause":"semantic_manifest_failed"}),
        );
        assert!(codebase_index_abort(&update, Some("mcp.another.index_repository")).is_none());
    }

    #[tokio::test]
    async fn codex_activity_does_not_promote_unbound_or_lookalike_replies() {
        let f = Streaming::new();
        let tool = "project_read";
        let args = json!({"path":"README.md","limit":2001});
        let data = json!({"code":"invalid_arguments","field":"arguments.limit",
            "reason":"number_out_of_bounds","hint":VALIDATION_HINT});
        let wrapper = validation_message(tool, &data);
        let bad_code = "other_credential_like_code";
        for id in [
            "external",
            "missing-start",
            "untyped",
            "result-text",
            "wrong-field",
            "wrong-tool",
            "suffix",
            "oversized",
            "private-code",
            "fake-static",
            "tool-refusal",
        ] {
            let server = if id == "external" {
                "external"
            } else {
                "cortex"
            };
            let mut start = codex_mcp_item(id, server, tool, &args);
            if id == "private-code" {
                start["rawInput"]["arguments"]["credential"] = json!("fixture-secret-activity");
            }
            if id == "untyped" {
                start["_meta"] = json!({"cortexMcpTool":tool});
            }
            if id != "missing-start" {
                record_codex_mcp(&f, start.clone()).await;
            }
            let mut error = wrapper.clone();
            let mut result = Value::Null;
            match id {
                "external" | "missing-start" | "untyped" => {}
                "result-text" => {
                    result = json!({"content":[{"type":"text","text":wrapper["message"]}]});
                    error = Value::Null;
                }
                "wrong-field" => {
                    let mut wrong = data.clone();
                    wrong["field"] = json!("arguments.credential");
                    error = validation_message(tool, &wrong);
                }
                "wrong-tool" => error = validation_message("project_git", &data),
                "suffix" | "oversized" => {
                    let tail = if id == "suffix" {
                        "\nextra text".to_owned()
                    } else {
                        " ".repeat(2048)
                    };
                    error["message"] =
                        json!(format!("{}{tail}", wrapper["message"].as_str().unwrap()));
                }
                "private-code" | "fake-static" | "tool-refusal" => {
                    error = Value::Null;
                    result = crate::native_tool_errors::reply(match id {
                        "private-code" => bad_code,
                        "fake-static" => "metadata_only_requires_credential_file",
                        _ => "file_missing",
                    });
                }
                _ => unreachable!(),
            }
            record_codex_mcp(&f, codex_mcp_end(&start, "failed", result, error)).await;
        }
        let rows = recorded_mcp_rows(&f).await;
        let failed: Vec<_> = rows
            .iter()
            .filter(|row| row["status"] == "failed")
            .collect();
        assert_eq!(failed.len(), 11);
        for row in failed {
            let failure = &row["_meta"]["cortexToolFailure"];
            let id = row["toolCallId"].as_str().unwrap();
            assert_eq!(
                failure["code"],
                if id.ends_with(":tool-refusal") {
                    "file_missing"
                } else if id.ends_with(":external") {
                    "native_command_failed"
                } else if id.ends_with(":missing-start") {
                    "native_tool_failed"
                } else {
                    "cortex_tool_failed"
                },
                "{id}"
            );
            assert!(failure.get("field").is_none(), "{id}");
            assert!(failure.get("tool").is_none(), "{id}");
            assert!(!row.to_string().contains("fixture-secret-activity"), "{id}");
        }
    }

    #[tokio::test]
    async fn refusal_code_survives_inline_read_blocks() {
        use cortex_engine::environment::EngineKind;
        let f = Streaming::new();
        let refusal = json!({"code":"review_file_coverage_required"}).to_string();
        let big_read = json!({"path":"a.rs","content":"x".repeat(3 * TEXT_LIMIT),
            "code":"not_a_refusal_in_read_text"})
        .to_string();
        let edit = json!({"code":"gateway_edit_not_found"}).to_string();
        let block = |t: &str| json!({"type":"content","content":{"type":"text","text":t}});
        for (id, blocks) in [
            ("coverage", vec![block(&refusal), block(&big_read)]),
            (
                "fenced",
                vec![block(&format!("```\n{refusal}\n```")), block(&big_read)],
            ),
            ("edit", vec![block(&edit), block("{\"path\":\"b.rs\"}")]),
        ] {
            for update in [
                json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"mcp__cortex__project_read","status":"pending"}),
                json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"failed","content":blocks}),
            ] {
                record(
                    f.executor(),
                    &f.credential,
                    "wire",
                    EngineKind::Claude,
                    json!({"sessionId":"wire","update":update}),
                )
                .await
                .unwrap();
            }
        }
        settle(&f).await;
        f.executor()
            .read(|db| {
                let rows = display_updates(db, Some("failed"))?;
                assert_eq!(rows.len(), 3);
                for (row, code) in rows.iter().zip([
                    "review_file_coverage_required",
                    "review_file_coverage_required",
                    "gateway_edit_not_found",
                ]) {
                    assert_eq!(row["_meta"]["cortexToolFailure"]["code"], code);
                    assert_eq!(
                        row["_meta"]["cortexToolFailure"]["reason"],
                        "tool_reported_code"
                    );
                }
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn deferred_text_commits_after_the_window_and_on_shutdown() {
        let mut s = Streaming::new();
        s.chunk("windowed").await;
        tokio::time::sleep(cortex_core::store::executor::DEFER_WINDOW * 4).await;
        let count = |executor: &Arc<StoreExecutor>| {
            executor
                .read(|db| {
                    Ok(
                        db.query_row("SELECT count(*) FROM host_transcript", [], |r| {
                            r.get::<_, i64>(0)
                        })?,
                    )
                })
                .unwrap()
        };
        assert_eq!(count(s.executor()).await.unwrap().unwrap(), 1);
        s.chunk("at shutdown").await;
        let executor = s.executor.take().unwrap();
        tokio::task::spawn_blocking(move || drop(executor))
            .await
            .unwrap();
        let store = Store::open(s.key.clone(), OpenMode::Initialize).unwrap();
        let texts = store.read(|db| transcript_texts(db, None)).unwrap();
        assert_eq!(texts, ["windowed", "at shutdown"]);
    }

    fn transcript_texts(
        db: &rusqlite::Connection,
        session: Option<&str>,
    ) -> CoreResult<Vec<String>> {
        let rows = db
            .prepare(
                "SELECT session_id,seq,text FROM host_transcript
                 WHERE ?1 IS NULL OR session_id=?1
                 ORDER BY seq",
            )?
            .query_map([session], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(session, seq, raw)| journal::resolve(db, &session, seq, "text", raw))
            .collect()
    }

    #[test]
    fn only_a_completed_compaction_marker_becomes_a_divider_update() {
        let wrap = |u| json!({"sessionId":"s","update":u});
        let Some(Display::Update(u)) = display(
            &wrap(json!({"sessionUpdate":"compaction_update",
            "compactionId":"k","status":"completed","summary":[{"type":"text","text":"private"}]})),
            "s",
            "a",
            "r",
            &json!({}),
        )
        .unwrap() else {
            panic!("no divider")
        };
        assert_eq!(
            u,
            json!({"sessionUpdate":"compaction_update","toolCallId":"a:compaction:k","status":"completed"})
        );
        for update in [
            json!({"sessionUpdate":"compaction_update","compactionId":"k","status":"in_progress"}),
            json!({"sessionUpdate":"compaction_update","status":"completed"}),
            json!({"sessionUpdate":"compaction_summary_chunk","compactionId":"k","content":{"type":"text","text":"private"}}),
        ] {
            assert!(display(&wrap(update), "s", "a", "r", &json!({}))
                .unwrap()
                .is_none());
        }
    }
    #[test]
    fn only_public_messages_and_minimal_tool_activity_are_projected() {
        let wrap = |u| json!({"sessionId":"s","update":u});
        assert!(display(&wrap(json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"private"}})), "s","a","r",&json!({})).unwrap().is_none());
        let item = display(&wrap(json!({"sessionUpdate":"tool_call","toolCallId":"c","title":"Read",
            "status":"completed","rawInput":{"secret":"hush","note":"shown"},"rawOutput":"shown result","content":[{"text":"shown"}]})), "s","a","r",&json!({})).unwrap().unwrap();
        let Display::Update(v) = item else { panic!() };
        assert_eq!(v["toolCallId"], "a:c");
        assert_eq!(
            v["rawInput"],
            json!({"secret":"[REDACTED]","note":"shown"}),
            "only a credential-named value is masked"
        );
        assert_eq!(v["rawOutput"], "shown result");
        assert!(!v.to_string().contains("hush"));
        assert!(display(&wrap(json!({})), "other", "a", "r", &json!({})).is_err());
        let Display::Message(text, _) = display(&wrap(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"😀".repeat(16_001)}})),"s","a","r",&json!({})).unwrap().unwrap() else { panic!() };
        assert!(text.ends_with("[Content clipped]"));
    }

    /// Tool calls in the shapes claude-agent-acp 0.107 and codex-acp send them
    /// (Cortex MCP and native tools). Retained rows used to keep only the title.
    fn engine_calls() -> Vec<Value> {
        vec![
            json!({"sessionUpdate":"tool_call","toolCallId":"read","status":"pending","title":"mcp__cortex__project_read","kind":"other",
                "rawInput":{"path":"src/app.ts","offset":1,"limit":40,"line_numbers":true},
                "content":[{"type":"content","content":{"type":"text","text":"VISIBLE READ BODY"}}]}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"read","status":"completed","rawOutput":"VISIBLE READ BODY",
                "content":[{"type":"content","content":{"type":"text","text":"VISIBLE READ BODY"}}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"skill","status":"pending","title":"mcp__cortex__read_skill","kind":"other","rawInput":{"skill":"orchestrator-protocol"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"plan","status":"pending","title":"mcp__cortex__plan_submit","kind":"other",
                "rawInput":{"plan":{"nodes":[{"goal":"VISIBLE PLAN"}]},"request_key":"VISIBLE-KEY"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"edit","status":"pending","title":"mcp__cortex__project_edit","kind":"other",
                "rawInput":{"path":"src/a.ts","edits":[{"old_string":"let a = 1;","new_string":"let a = 2;","replace_all":false}],"request_key":"VISIBLE-KEY"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"write","status":"pending","title":"mcp__cortex__project_write","kind":"other",
                "rawInput":{"path":"notes.md","content":"hello\nworld","expected_sha256":"VISIBLE-HASH","request_key":"VISIBLE-KEY"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"cmd","status":"pending","title":"mcp__cortex__command_run","kind":"other",
                "rawInput":{"argv":["git","status","--short"],"request_key":"VISIBLE-KEY","timeout_seconds":30}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"bash","status":"pending","title":"curl -H 'Authorization: Bearer abcdefgh12345678' https://x.test","kind":"execute",
                "rawInput":{"command":"curl -H 'Authorization: Bearer abcdefgh12345678' https://x.test","description":"VISIBLE DESCRIPTION"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"native-edit","status":"pending","title":"Edit src/b.ts","kind":"edit",
                "rawInput":{"file_path":"/p/src/b.ts","old_string":"old line","new_string":"new line"},
                "locations":[{"path":"/p/src/b.ts","line":3}],
                "content":[{"type":"diff","path":"/p/src/b.ts","oldText":"old line","newText":"new line"}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"grep","status":"pending","title":"grep \"TODO\" src","kind":"search","rawInput":{"pattern":"TODO","path":"src","output_mode":"VISIBLE MODE"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"codex-read","status":"pending","title":"mcp.cortex.project_read","kind":"other",
                "rawInput":{"server":"cortex","tool":"project_read","arguments":{"path":"src/c.ts","VISIBLE":"x"}}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"report","status":"pending","title":"mcp__cortex__draft_write","kind":"edit",
                "rawInput":{"draft_id":"d_1","content":"VISIBLE REPORT","request_key":"VISIBLE-KEY"},
                "content":[{"type":"diff","path":"report.md","newText":"VISIBLE REPORT"}]}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"report","content":[{"type":"diff","path":"report.md","newText":"VISIBLE REPORT"}],
                "rawInput":{"content":"VISIBLE REPORT"}}),
        ]
    }
    /// claude-agent-acp 0.107 announces a call with its title and no input, then
    /// sends the input and the result in untitled updates (seen in a retained
    /// live store); codex-acp 2.6 reports an MCP result as `rawOutput`.
    fn split_calls() -> Vec<Value> {
        let refusal = json!({"code":"plan_invalid","recorded":false,"message":"No plan was recorded (plan_invalid). Correct the proposal and submit it again."}).to_string();
        vec![
            json!({"sessionUpdate":"tool_call","toolCallId":"claude-write","status":"pending","title":"mcp__cortex__project_write","kind":"other"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-write","rawInput":{"path":"ARCHITECTURE.md","content":"# Architecture\n\nModules.","request_key":"VISIBLE-KEY"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-write","status":"completed"}),
            json!({"sessionUpdate":"tool_call","toolCallId":"claude-plan","status":"pending","title":"mcp__cortex__plan_submit","kind":"other"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-plan","rawInput":{"plan":{"nodes":[{"goal":"VISIBLE PLAN"}]}}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-plan","status":"failed",
                "content":[{"type":"content","content":{"type":"text","text":format!("```\n{refusal}\n```")}}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"claude-draft","status":"pending","title":"mcp__cortex__draft_write","kind":"edit"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-draft","rawInput":{"draft_id":"d_2","content":"VISIBLE DRAFT"},"status":"failed",
                "content":[{"type":"content","content":{"type":"text","text":"```\n{\"code\":\"x\",\"message\":\"VISIBLE DRAFT\"}\n```"}}]}),
            json!({"sessionUpdate":"tool_call","toolCallId":"claude-bash","status":"pending","title":"npm test","kind":"execute","rawInput":{"command":"npm test"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"claude-bash","status":"failed",
                "content":[{"type":"content","content":{"type":"text","text":"```console\nVISIBLE OUTPUT\n```"}}],"rawOutput":"VISIBLE OUTPUT"}),
            json!({"sessionUpdate":"tool_call","toolCallId":"codex-plan","status":"in_progress","title":"mcp.cortex.plan_submit","kind":"execute",
                "rawInput":{"server":"cortex","tool":"plan_submit","arguments":{"plan":"VISIBLE PLAN"}}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"codex-plan","status":"failed",
                "rawOutput":{"result":{"content":[{"type":"text","text":refusal}],"isError":true},"error":null}}),
        ]
    }
    fn displayed_after(update: Value, prior: &Value) -> Value {
        match display(
            &json!({"sessionId":"s","update":update}),
            "s",
            "xa_1",
            "orchestrator",
            prior,
        )
        .unwrap()
        {
            Some(Display::Update(v)) => v,
            _ => panic!("not an update"),
        }
    }
    fn displayed(update: Value) -> Value {
        displayed_after(update, &json!({}))
    }

    #[test]
    fn command_output_distinguishes_empty_from_absent_in_split_updates() {
        let prior = displayed(json!({"sessionUpdate":"tool_call","toolCallId":"c",
            "title":"Bash","kind":"execute","rawInput":{"command":"true"}}));
        for (fields, expected) in [
            (json!({}), None),
            (json!({"rawOutput":null,"content":[]}), None),
            (
                json!({"rawOutput":{"exit_code":0},"content":[{"type":"terminal","terminalId":"t"}]}),
                None,
            ),
            (json!({"rawOutput":""}), Some("")),
            (json!({"rawOutput":{"stdout":""}}), Some("")),
            (
                json!({"rawOutput":{"stdout":"","error":{"message":"failed"}}}),
                Some(r#"{"message":"failed"}"#),
            ),
            (
                json!({"content":[{"type":"content","content":{"type":"text","text":""}}]}),
                Some(""),
            ),
            (
                json!({"rawOutput":"","content":[{"type":"text","text":"recorded"}]}),
                Some("recorded"),
            ),
            (
                json!({"rawOutput":{"stdout":"","stderr":"OPENAI_API_KEY=sk-qa0123456789abcdefghijklmnop"}}),
                Some("OPENAI_API_KEY=[REDACTED]"),
            ),
        ] {
            let mut update = json!({"sessionUpdate":"tool_call_update","toolCallId":"c",
                "status":"completed"});
            update
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let shown = displayed_after(update, &prior);
            assert_eq!(
                shown.get("rawOutput"),
                expected.map(Value::from).as_ref(),
                "{fields}"
            );
        }
    }

    #[test]
    fn command_output_does_not_change_other_mcp_execute_results() {
        for (title, expected) in [
            ("mcp.cortex.command_run", ""),
            ("mcp__cortex__outside_command", ""),
            ("mcp.cortex.plan_submit", r#"{"stdout":""}"#),
        ] {
            let shown = displayed(json!({"sessionUpdate":"tool_call","toolCallId":"c",
                "title":title,"kind":"execute","rawOutput":{"stdout":""}}));
            assert_eq!(shown["rawOutput"], expected, "{title}");
        }
    }

    /// What `record` retains for each update in order, the call's first titled
    /// retained row standing in for `prior_call`.
    fn retained(updates: Vec<Value>) -> Vec<Value> {
        let mut rows: Vec<Value> = Vec::new();
        for u in updates {
            let first = rows.iter().find(|r| {
                r["toolCallId"] == format!("xa_1:{}", u["toolCallId"].as_str().unwrap())
                    && r["title"].is_string()
            });
            let prior = if u.get("title").is_none() {
                first
                    .map(|r| json!({"title":r["title"],"kind":r["kind"]}))
                    .unwrap_or(json!({}))
            } else {
                json!({})
            };
            rows.push(displayed_after(u, &prior));
        }
        rows
    }

    #[test]
    fn an_untitled_update_keeps_its_calls_input_result_and_refusal() {
        let rows = retained(split_calls());
        // The write's text arrives in an untitled update; the retained title says it is a project write.
        assert_eq!(
            rows[1]["rawInput"],
            json!({"path":"ARCHITECTURE.md","content":"# Architecture\n\nModules.","request_key":"VISIBLE-KEY"})
        );
        let reason =
            "No plan was recorded (plan_invalid). Correct the proposal and submit it again.";
        assert_eq!(
            rows[5]["failure"], reason,
            "claude-agent-acp fences the refusal JSON"
        );
        assert_eq!(
            rows[11]["failure"], reason,
            "codex-acp reports it as rawOutput"
        );
        assert_eq!(rows[7]["failure"], "VISIBLE DRAFT");
        assert_eq!(
            rows[7]["rawInput"]["content"], "VISIBLE DRAFT",
            "a draft body is the call's real input"
        );
        assert!(
            rows[9].get("failure").is_none(),
            "an engine tool's own output is not a refusal"
        );
        assert_eq!(
            rows[9]["rawOutput"], "VISIBLE OUTPUT",
            "the shell result is the row's output, unfenced"
        );
        assert_eq!(
            rows[5]["rawOutput"],
            r#"{"code":"plan_invalid","message":"No plan was recorded (plan_invalid). Correct the proposal and submit it again.","recorded":false}"#
        );
        // An untitled update needs no retained title to be shown.
        let blind = displayed(split_calls()[1].clone());
        assert_eq!(blind["rawInput"]["path"], "ARCHITECTURE.md");
        assert_eq!(displayed(split_calls()[5].clone())["failure"], reason);
        // A refusal text is bounded.
        let long = displayed_after(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"x","status":"failed",
            "content":[{"type":"content","content":{"type":"text","text":json!({"message":"m".repeat(5000)}).to_string()}}]}),
            &json!({"title":"orchestrator: mcp__cortex__plan_submit"}),
        );
        assert!(long["failure"].as_str().unwrap().chars().count() < 1100);
    }

    #[test]
    fn prior_call_reads_the_announcement_of_the_same_task_call() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE acp_host_sessions(session_id TEXT, task_id TEXT);
            CREATE TABLE host_updates(session_id TEXT, seq INTEGER, update_json TEXT, created_at TEXT);
            INSERT INTO acp_host_sessions VALUES ('s','task'),('other','elsewhere');").unwrap();
        for (session, seq, row) in [
            (
                "other",
                0,
                json!({"toolCallId":"xa_1:c","sessionUpdate":"tool_call","title":"worker-x: mcp__cortex__draft_write","kind":"edit"}),
            ),
            (
                "s",
                1,
                json!({"toolCallId":"xa_1:c","sessionUpdate":"tool_call_update"}),
            ),
            (
                "s",
                2,
                json!({"toolCallId":"xa_1:c","sessionUpdate":"tool_call","title":"worker-x: mcp__cortex__project_write","kind":"other","rawInput":{"path":"a","content":"secret"}}),
            ),
            (
                "s",
                3,
                json!({"toolCallId":"xa_1:c","sessionUpdate":"tool_call_update","title":"later"}),
            ),
        ] {
            db.execute(
                "INSERT INTO host_updates VALUES (?,?,?,'now')",
                (session, seq, row.to_string()),
            )
            .unwrap();
        }
        let untitled =
            json!({"sessionUpdate":"tool_call_update","toolCallId":"c","rawInput":{"path":"a"}});
        assert_eq!(
            prior_call(&db, "task", "xa_1", &untitled).unwrap(),
            json!({"title":"worker-x: mcp__cortex__project_write","kind":"other","rawInput":{"path":"a","content":"secret"}})
        );
        // A terminal update without its own payload still reuses the call's announcement.
        assert_eq!(
            prior_call(
                &db,
                "task",
                "xa_1",
                &json!({"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed"})
            )
            .unwrap(),
            json!({"title":"worker-x: mcp__cortex__project_write","kind":"other","rawInput":{"path":"a","content":"secret"}})
        );
        assert_eq!(prior_call(&db, "task", "xa_1", &json!({"sessionUpdate":"tool_call_update","toolCallId":"c","title":"t","rawInput":{}})).unwrap(), json!({}));
        assert_eq!(
            prior_call(&db, "task", "xa_2", &untitled).unwrap(),
            json!({"title":null,"kind":null})
        );
    }

    #[test]
    fn tool_rows_keep_their_real_input_and_result_but_never_a_credential() {
        let rows: Vec<Value> = engine_calls().into_iter().map(displayed).collect();
        let all = serde_json::to_string(&rows).unwrap();
        assert!(!all.contains("abcdefgh12345678"), "{all}");
        assert_eq!(rows[0]["title"], "orchestrator: mcp__cortex__project_read");
        assert_eq!(rows[0]["kind"], "other");
        assert_eq!(
            rows[0]["rawInput"],
            json!({"path":"src/app.ts","offset":1,"limit":40,"line_numbers":true})
        );
        assert_eq!(rows[0]["rawOutput"], "VISIBLE READ BODY");
        assert_eq!(rows[1]["rawOutput"], "VISIBLE READ BODY");
        assert_eq!(
            rows[2]["rawInput"],
            json!({"skill":"orchestrator-protocol"})
        );
        assert_eq!(
            rows[3]["rawInput"]["plan"],
            json!({"nodes":[{"goal":"VISIBLE PLAN"}]})
        );
        assert_eq!(rows[3]["rawInput"]["request_key"], "VISIBLE-KEY");
        assert_eq!(
            rows[4]["rawInput"],
            json!({"path":"src/a.ts","edits":[{"old_string":"let a = 1;","new_string":"let a = 2;","replace_all":false}],"request_key":"VISIBLE-KEY"})
        );
        assert_eq!(rows[5]["rawInput"]["content"], "hello\nworld");
        assert_eq!(
            rows[6]["rawInput"],
            json!({"argv":["git","status","--short"],"request_key":"VISIBLE-KEY","timeout_seconds":30})
        );
        assert!(rows[7]["rawInput"]["command"]
            .as_str()
            .unwrap()
            .starts_with("curl -H 'Authorization: "));
        assert_eq!(rows[7]["rawInput"]["description"], "VISIBLE DESCRIPTION");
        assert_eq!(rows[8]["rawInput"]["old_string"], "old line");
        assert_eq!(
            rows[8]["locations"],
            json!([{"path":"/p/src/b.ts","line":3}])
        );
        assert_eq!(
            rows[8]["content"],
            json!([{"type":"diff","path":"/p/src/b.ts","oldText":"old line","newText":"new line"}])
        );
        assert_eq!(
            rows[9]["rawInput"],
            json!({"pattern":"TODO","path":"src","output_mode":"VISIBLE MODE"})
        );
        assert_eq!(
            rows[10]["rawInput"],
            json!({"server":"cortex","tool":"project_read","arguments":{"path":"src/c.ts","VISIBLE":"x"}})
        );
        assert_eq!(rows[11]["rawInput"]["content"], "VISIBLE REPORT");
        assert_eq!(rows[11]["rawInput"]["draft_id"], "d_1");
        // A credential-named argument is masked wherever it nests; its neighbours stay.
        let secret = displayed(
            json!({"sessionUpdate":"tool_call","toolCallId":"s","title":"mcp__cortex__command_run",
            "rawInput":{"argv":["deploy"],"env":{"API_TOKEN":"tok-123456","REGION":"eu"},"sudo_password":"hunter2","timeout_seconds":5}}),
        );
        assert_eq!(
            secret["rawInput"],
            json!({"argv":["deploy"],"env":{"API_TOKEN":"[REDACTED]","REGION":"eu"},"sudo_password":"[REDACTED]","timeout_seconds":5})
        );
        let leak = displayed(
            json!({"sessionUpdate":"tool_call","toolCallId":"l","title":"mcp__cortex__command_run",
            "rawInput":{"argv":["printf","OPENAI_API_KEY=sk-qa0123456789abcdefghijklmnop\\n"],"graphRevision":"ab12".repeat(16),"input_tokens":42,"tokens":"many"}}),
        );
        assert_eq!(leak["rawInput"]["argv"][1], "OPENAI_API_KEY=[REDACTED]");
        assert_eq!(leak["rawInput"]["graphRevision"], "ab12".repeat(16));
        assert_eq!(leak["rawInput"]["input_tokens"], 42);
        assert_eq!(leak["rawInput"]["tokens"], "many");
        // A result keeps its text in the Claude (content blocks) and Codex (rawOutput.result) shapes.
        let codex = displayed_after(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"q","status":"completed",
            "rawOutput":{"result":{"content":[{"type":"text","text":"batch ok"}],"isError":false},"error":null}}),
            &json!({"title":"mcp.cortex.read_batch"}),
        );
        assert_eq!(codex["rawOutput"], "batch ok");
        let claude = displayed(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"q","status":"completed",
            "content":[{"type":"content","content":{"type":"text","text":"batch ok too"}},{"type":"terminal","terminalId":"t"}]}),
        );
        assert_eq!(claude["rawOutput"], "batch ok too");
        // Bounds hold for every selected text.
        let long = displayed(
            json!({"sessionUpdate":"tool_call","toolCallId":"big","title":"Write a.txt","kind":"edit",
            "rawInput":{"file_path":"a.txt","content":"x".repeat(40_000)}}),
        );
        assert!(long["rawInput"]["content"]
            .as_str()
            .unwrap()
            .ends_with("[Content clipped]"));
        assert!(long.to_string().len() < 17_000);
    }

    #[test]
    fn incomplete_batch_diagnostics_only_include_registered_member_causes() {
        for (observed, expected) in [
            ("file_missing", "file_missing"),
            ("unknown_fixture", "read_batch_member_failed"),
            ("credential_in_publication", "read_batch_member_failed"),
        ] {
            let batch = json!({"outcome":"incomplete","results":[
                {"id":"one","tool":"project_read","status":"ok","result":{"code":"not_found"}},
                {"id":"two","tool":"project_read","status":"error","error":{"code":observed}},
                {"id":"three","tool":"project_read","status":"error","error":{"code":observed}}
            ]});
            let row = displayed_after(
                json!({"sessionUpdate":"tool_call_update","toolCallId":"mixed","status":"failed",
                    "rawOutput":{"result":{"structuredContent":batch},"error":null}}),
                &json!({"title":"orchestrator: mcp.cortex.read_batch"}),
            );
            let failure = &row["_meta"]["cortexToolFailure"];
            assert_eq!(failure["code"], expected);
            assert_eq!(failure["causes"], json!([expected]));
            assert_eq!(failure["tool"], "read_batch");
            assert!(row["failure"].as_str().unwrap().contains(expected));
        }
    }

    #[test]
    fn batch_timeline_distinguishes_pages_deferred_items_and_errors_before_clipping() {
        let title = json!({"title":"mcp.cortex.read_batch"});
        let mut complete = json!({"outcome":"complete","executed_count":2,"returned_count":1,"deferred_count":1,
        "results":[
            {"id":"page","tool":"read_large_output","status":"ok","result":{"complete":false,"large_output_id":"lo_page","next_offset":42}},
            {"id":"later","tool":"read_report","status":"deferred","large_output_id":"lo_example"}
        ]});
        let shown = displayed_after(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"ok",
            "status":"completed","rawOutput":{"result":{"structuredContent":complete,"isError":false}}}),
            &title,
        );
        assert!(shown["failure"].is_null());
        assert_eq!(
            shown["batchNotice"],
            "More pages to read (1). Results retained for a separate read (1)."
        );
        let mut retained = shown.clone();
        retained["title"] = title["title"].clone();
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let raw = retained.to_string();
        let call = retained["toolCallId"].as_str().unwrap();
        let (step, _) =
            cortex_core::projections::tool_step_from(&db, "s", 1, &raw, call, &[raw.clone()])
                .unwrap()
                .unwrap();
        assert!(step.contains("More pages to read (1)."), "{step}");
        assert!(step.contains(r#""status":"paged""#), "{step}");
        assert!(step.contains(r#""status":"deferred""#), "{step}");
        assert!(step.contains(r#""status":"completed""#), "{step}");

        complete["outcome"] = json!("incomplete");
        complete["results"][0]["result"]["chunk"] = json!("page body ".repeat(1700));
        complete["results"].as_array_mut().unwrap().extend([
            json!({"id":"missing","tool":"read_report","status":"error","error":{"code":"not_found"}}),
            json!({"id":"unrun","tool":"list_reports","status":"not_run","reason":"batch_budget_exhausted"}),
        ]);
        let shown = displayed_after(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"mixed",
            "status":"failed","content":[{"type":"content","content":{"type":"text","text":format!("\x60\x60\x60\n{complete}\n\x60\x60\x60")}}]}),
            &title,
        );
        assert_eq!(
            shown["batchNotice"],
            "More pages to read (1). Results retained for a separate read (1)."
        );
        assert_eq!(shown["failure"], "Failed: missing (read_report: not_found). Did not run: unrun (list_reports: batch_budget_exhausted).");
        let failure = &shown["_meta"]["cortexToolFailure"];
        assert_eq!(failure["code"], "read_batch_multiple_failures");
        assert_eq!(
            failure["causes"],
            json!(["batch_budget_exhausted", "not_found"])
        );
        assert!(shown["rawOutput"]
            .as_str()
            .unwrap()
            .ends_with("[Content clipped]"));

        let invalid = crate::native_tool_errors::batch_member_arguments(
            "calls[4].arguments.limit",
            "read_report",
            "number_out_of_bounds",
        );
        let shown = displayed_after(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"invalid",
            "status":"failed","rawOutput":{"result":invalid}}),
            &title,
        );
        assert!(shown["batchNotice"].is_null());
        assert_eq!(
            shown["failure"],
            "No reads ran. read_report: calls[4].arguments.limit (number_out_of_bounds)."
        );
    }

    /// The retained rows read back through the Workspace history projection as
    /// rows that name their file, skill, command or edit.
    #[test]
    fn retained_activity_projects_paths_skills_commands_and_diffs() {
        use cortex_core::{
            lifecycle::TaskMachine, projections::ProjectionReader, OpenMode, ProjectKey, Store,
            StoreChannel,
        };
        use std::os::unix::fs::DirBuilderExt;
        use workspace_protocol::{
            core::{CoreQuery, Page},
            read::QueryReply,
        };
        let dir = std::env::temp_dir().join(format!(
            "cortex-native-activity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let key = ProjectKey::new(&dir, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("runtime", "goal", "owner")
            .unwrap();
        let root = dir.to_str().unwrap().to_owned();
        let rows: Vec<String> = retained(engine_calls().into_iter().chain(split_calls()).collect())
            .iter()
            .map(Value::to_string)
            .collect();
        store.write(move |db| {
            db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','2026-11-17T00:00:00Z',1)", [&root])?;
            db.execute("INSERT INTO acp_host_sessions VALUES ('session',?,'runtime','{\"name\":\"cortex-native\"}','{}','[]','2026-11-17T00:00:00Z',NULL)", [&root])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at) VALUES ('task','p','Description',1,'execution','2026-11-17T00:00:00Z')", [])?;
            db.execute("INSERT INTO workspace_executions VALUES ('execution','task','runtime','session',1,1,'2026-11-17T00:00:00Z')", [])?;
            for (seq, row) in rows.iter().enumerate() {
                db.execute("INSERT INTO host_updates VALUES ('session',?,?,'2026-11-17T00:00:00Z')", rusqlite::params![seq as i64, row])?;
            }
            Ok(())
        }).unwrap();
        let reader = ProjectionReader::new(
            Store::open(key, OpenMode::LiveReadOnly).unwrap(),
            "p".into(),
            "owner".into(),
        )
        .unwrap();
        let QueryReply::History(page) = reader
            .query(CoreQuery::History(Page {
                target: "task".into(),
                cursor: None,
                limit: 100,
            }))
            .unwrap()
            .data
        else {
            panic!()
        };
        let _ = std::fs::remove_dir_all(&dir);
        let steps: Vec<Value> = page
            .items
            .iter()
            .filter_map(|r| {
                r.text
                    .as_deref()?
                    .strip_prefix("Workspace step: ")
                    .map(|s| serde_json::from_str(s).unwrap())
            })
            .collect();
        let call = |id: &str| {
            steps
                .iter()
                .rev()
                .find(|s| s["callId"] == format!("xa_1:{id}"))
                .cloned()
                .unwrap_or_else(|| panic!("{id}: {steps:?}"))
        };
        let all = serde_json::to_string(&page).unwrap();
        assert!(!all.contains("abcdefgh12345678"), "{all}");
        assert_eq!(call("read")["path"], "src/app.ts");
        assert_eq!(call("read")["status"], "completed");
        assert_eq!(call("skill")["ref"], "orchestrator-protocol");
        assert_eq!(call("edit")["path"], "src/a.ts");
        assert_eq!(
            (
                call("edit")["oldText"].as_str(),
                call("edit")["newText"].as_str()
            ),
            (Some("let a = 1;"), Some("let a = 2;"))
        );
        assert_eq!(call("write")["newText"], "hello\nworld");
        assert_eq!(call("cmd")["command"], "git status --short");
        assert_eq!(call("native-edit")["path"], "/p/src/b.ts");
        assert_eq!(call("native-edit")["newText"], "new line");
        assert_eq!(call("grep")["query"], "TODO");
        assert_eq!(call("codex-read")["path"], "src/c.ts");
        assert!(call("report").get("newText").is_none());
        // The engine shapes that split a call: the write's text and both refusals read back.
        assert_eq!(
            (
                call("claude-write")["path"].as_str(),
                call("claude-write")["newText"].as_str()
            ),
            (Some("ARCHITECTURE.md"), Some("# Architecture\n\nModules."))
        );
        let reason =
            "No plan was recorded (plan_invalid). Correct the proposal and submit it again.";
        assert_eq!(call("claude-plan")["failure"], reason);
        assert_eq!(call("claude-plan")["status"], "failed");
        assert_eq!(call("codex-plan")["failure"], reason);
        assert!(call("claude-bash").get("failure").is_none());
        assert_eq!(call("claude-draft")["failure"], "VISIBLE DRAFT");
        // Every other call reads back with its real arguments and result; a file read or edit keeps its link and diff.
        let input =
            |id: &str| serde_json::from_str::<Value>(call(id)["input"].as_str().unwrap()).unwrap();
        assert_eq!(
            input("plan")["plan"],
            json!({"nodes":[{"goal":"VISIBLE PLAN"}]})
        );
        assert_eq!(input("report")["content"], "VISIBLE REPORT");
        assert_eq!(input("cmd")["timeout_seconds"], 30);
        assert_eq!(call("claude-bash")["output"], "VISIBLE OUTPUT");
        assert_eq!(
            call("claude-plan")["output"]
                .as_str()
                .unwrap()
                .contains("plan_invalid"),
            true
        );
        assert!(call("read").get("input").is_none() && call("read").get("output").is_none());
        assert!(call("edit").get("input").is_none());
    }
}

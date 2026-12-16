//! The real actions behind an OpenCode Code Mode `execute` step.
//!
//! OpenCode (2.x) sends one `tool_call` of kind `other`, titled `<role>: execute`, whose
//! `rawInput.code` is a script. The actions that matter are Cortex gateway calls the script
//! makes (`tools.cortex.project_read(...)`, `command_run`, ...), which reach the runtime on
//! the worker's channel while the step is open. New OpenCode sessions display successful
//! project reads separately, including computed paths. Other calls are annotated here:
//!
//! 1. calls the runtime recorded on the step's channel between the step's first and last
//!    update (commands, report reads, project writes and edits), `source: "linked"`;
//! 2. calls named with literal arguments in the script itself, `source: "script"`, for the
//!    tools the runtime does not record per call (reads, searches, listings) or when nothing
//!    could be linked.
//!
//! Display only: nothing here is authority, and nothing is evaluated.
use super::{field, history::shell_word};
use crate::CoreResult;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// Calls one step lists; a script that makes more is cut and says so.
const MAX_CALLS: usize = 12;
/// Longest text one call field keeps (characters).
const MAX_TEXT: usize = 300;
/// How much of a script is read for calls.
const MAX_SCAN: usize = 60_000;
/// Tools the runtime records one event for per call; a script mention of these is only used
/// when no event could be linked.
const RECORDED: [&str; 5] = [
    "command_run",
    "outside_command",
    "read_report",
    "project_write",
    "project_edit",
];

/// Whether this merged update is a Code Mode wrapper: kind `other`, titled `execute`
/// (after the role the runtime prefixes).
pub fn is_script(u: &Value) -> bool {
    let kind = field(u, "tool_kind").or_else(|| field(u, "kind"));
    let title = field(u, "title").unwrap_or("");
    kind == Some("other") && title.rsplit(": ").next().map(str::trim) == Some("execute")
}

pub(super) fn script_code(u: &Value) -> Option<String> {
    let raw = u
        .get("rawInput")
        .or_else(|| u.get("raw_input"))
        .or_else(|| u.get("input"))?;
    let parsed;
    let raw = match raw.as_str() {
        Some(s) => {
            parsed = serde_json::from_str::<Value>(s).ok()?;
            &parsed
        }
        None => raw,
    };
    field(raw, "code")
        .or_else(|| field(&raw["input"], "code"))
        .map(str::to_owned)
}

/// The calls of a Code Mode step, in the order they were made. Empty for a script that made
/// no Cortex call (pure computation).
pub fn calls(db: &Connection, session: &str, u: &Value) -> Vec<Value> {
    if !is_script(u) {
        return Vec::new();
    }
    let terminal = matches!(field(u, "status"), Some("completed" | "failed"));
    // A display read must never fail because the runtime tables are absent or unreadable.
    let linked = field(u, "toolCallId")
        .and_then(|call| linked(db, session, call, terminal).ok())
        .unwrap_or_default();
    merge_calls(u, linked)
}

pub(super) fn merge_calls(u: &Value, mut out: Vec<Value>) -> Vec<Value> {
    for call in super::code_mode_calls_for_update(u) {
        let tool = call["tool"].as_str().unwrap_or("");
        if RECORDED.contains(&tool)
            && call.get("server").is_none()
            && out
                .iter()
                .any(|e| e["source"] == "linked" && e["tool"] == tool)
        {
            continue;
        }
        if out.last() != Some(&call) {
            out.push(call);
        }
    }
    out.truncate(MAX_CALLS);
    out
}

// Read-only stores without these additive indexes retain literal hints. Never
// scan the task's event stream once per wrapper to supplement a display row.
// Unary + removes the column's text affinity so SQLite seeks the second
// (JSON expression) key of runtime_events_configured_channel as well.
const CHANNEL_SQL: &str =
    "SELECT c.channel_id FROM trusted_channels c INDEXED BY trusted_channels_by_worker_attempt
    WHERE c.task_id=?1 AND c.attempt_id=?2 AND EXISTS (
        SELECT 1 FROM runtime_events e INDEXED BY runtime_events_configured_channel
        WHERE e.task_id=?1 AND e.type='NATIVE_SESSION_CONFIGURED' AND json_valid(e.payload_json)
        AND json_extract(e.payload_json,'$.channel_id')=+c.channel_id
        AND instr(json_extract(e.payload_json,'$.engine_session_ref'),'native:'||?2||':')=1)
    LIMIT 2";
const EVENTS_SQL: &str = "SELECT type,payload_json FROM runtime_events INDEXED BY runtime_events_code_mode
    WHERE task_id=?1 AND type IN ('NATIVE_COMMAND_STARTED','REPORT_PAGE_READ','NATIVE_PROJECT_WRITTEN')
    AND json_valid(payload_json) AND json_extract(payload_json,'$.channel_id')=?4
    AND created_at>=?2 AND created_at<=coalesce(?3,'9999-12-31T23:59:59Z')
    ORDER BY created_at,id LIMIT 200";

fn linked(db: &Connection, session: &str, call: &str, terminal: bool) -> CoreResult<Vec<Value>> {
    let Some((attempt, _)) = call.split_once(':').filter(|(a, _)| !a.is_empty()) else {
        return Ok(vec![]);
    };
    let Some(task) = db
        .query_row(
            "SELECT task_id FROM acp_host_sessions WHERE session_id=?",
            [session],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
    else {
        return Ok(vec![]);
    };
    let updates = crate::store::journal::tool_updates(db)?;
    let window: (Option<String>, Option<String>, Option<String>) = db
        .query_row(
            &format!(
                "SELECT (SELECT created_at FROM {updates} WHERE session_id=?1
            AND tool_call_id=?2 ORDER BY seq LIMIT 1),
            created_at,json_extract(update_json,'$.status') FROM {updates} WHERE session_id=?1
            AND tool_call_id=?2 ORDER BY seq DESC LIMIT 1"
            ),
            (session, call),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or_default();
    let (Some(from), last, status) = window else {
        return Ok(vec![]);
    };
    // Replaying the opening update of an already finished step must not
    // attach commands from the next step on the same channel.
    let until = (terminal || matches!(status.as_deref(), Some("completed" | "failed")))
        .then_some(last)
        .flatten();
    let channels = db
        .prepare(CHANNEL_SQL)?
        .query_map((&task, attempt), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let [channel] = channels.as_slice() else {
        return Ok(vec![]);
    };
    let mut stmt = db.prepare(EVENTS_SQL)?;
    let rows = stmt
        .query_map((&task, &from, &until, channel), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<Value> = vec![];
    for (kind, payload) in rows {
        let p: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
        let entry = linked_entry(&kind, &p, |reference| finished_argv(db, &task, reference));
        if out.last() != Some(&entry) {
            out.push(entry);
        }
    }
    Ok(out)
}

pub(super) fn linked_entry(
    kind: &str,
    p: &Value,
    finished_argv: impl FnOnce(&str) -> Option<Vec<Value>>,
) -> Value {
    match kind {
        "NATIVE_COMMAND_STARTED" => {
            let argv = match p["argv"].as_array() {
                Some(a) => Some(a.clone()),
                None => field(p, "ref").and_then(|r| finished_argv(r)),
            };
            let mut e = json!({"tool":"command_run","source":"linked"});
            if let Some(reference) =
                field(p, "ref").filter(|r| r.starts_with("native-command:") && r.len() <= 256)
            {
                e["toolCallRef"] = json!(reference);
            }
            if let Some(text) = argv.and_then(|a| argv_text(&a)) {
                e["command"] = json!(clip(&text));
            }
            e
        }
        "REPORT_PAGE_READ" => {
            let mut e = json!({"tool":"read_report","source":"linked"});
            if let Some(id) = field(p, "report_id") {
                e["ref"] = json!(clip(id));
            }
            e
        }
        _ => {
            let tool = match field(p, "operation") {
                Some(t @ ("project_write" | "project_edit")) => t,
                _ => "project_write",
            };
            let mut e = json!({"tool":tool,"source":"linked"});
            if let Some(path) = field(p, "path") {
                e["path"] = json!(clip(path));
            }
            e
        }
    }
}

/// The argv a finished command receipt retained, for a start event that did not carry it.
fn finished_argv(db: &Connection, task: &str, command_ref: &str) -> Option<Vec<Value>> {
    let payload: String = db
        .query_row(
            "SELECT payload_json FROM runtime_events INDEXED BY runtime_events_finished_ref WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED' AND json_extract(payload_json,'$.receipt.tool_call_ref')=? ORDER BY id DESC LIMIT 1",
            (task, command_ref),
            |r| r.get(0),
        )
        .ok()?;
    let p: Value = serde_json::from_str(&payload).ok()?;
    p["receipt"]["argv"].as_array().cloned()
}

/// Render one complete argument vector using the same quoting as task history.
pub fn argv_text(argv: &[Value]) -> Option<String> {
    let words: Option<Vec<String>> = argv.iter().map(|v| v.as_str().map(shell_word)).collect();
    words.filter(|w| !w.is_empty()).map(|w| w.join(" "))
}

fn clip(s: &str) -> String {
    let mut text: String = s.chars().take(MAX_TEXT).collect();
    if s.chars().count() > MAX_TEXT {
        text.push('…');
    }
    text
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// A string literal starting at `chars[i]` (a quote), as its text and the index after it.
/// A template literal with an interpolation is not a literal.
fn string_literal(chars: &[char], i: usize) -> Option<(String, usize)> {
    let quote = *chars.get(i)?;
    if !matches!(quote, '"' | '\'' | '`') {
        return None;
    }
    let mut out = String::new();
    let mut j = i + 1;
    while j < chars.len() {
        match chars[j] {
            '\\' => {
                j += 1;
                match chars.get(j)? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    c => out.push(*c),
                }
            }
            '$' if quote == '`' && chars.get(j + 1) == Some(&'{') => return None,
            c if c == quote => return Some((out, j + 1)),
            c => out.push(c),
        }
        j += 1;
    }
    None
}

fn skip_ws(chars: &[char], mut i: usize) -> usize {
    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    i
}

/// The index after one expression that starts at `i`: up to a top-level `,` or the closing
/// `}` or `]` of the enclosing literal.
fn skip_value(chars: &[char], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < chars.len() {
        match chars[i] {
            '"' | '\'' | '`' => {
                i = match string_literal(chars, i) {
                    Some((_, next)) => next,
                    // A template with an interpolation: skip to its closing backtick.
                    None => {
                        let quote = chars[i];
                        let mut j = i + 1;
                        while j < chars.len() && chars[j] != quote {
                            j += if chars[j] == '\\' { 2 } else { 1 };
                        }
                        j + 1
                    }
                };
                continue;
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            ',' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    i
}

/// The literal arguments of an object-literal call `({ key: "value", ... })` that starts at
/// `i` (the `{`), by the names a row reads its target from.
fn literal_arguments(chars: &[char], mut i: usize) -> Map<String, Value> {
    let mut out = Map::new();
    i += 1;
    while i < chars.len() {
        i = skip_ws(chars, i);
        match chars.get(i) {
            None | Some('}') => break,
            Some(',') => {
                i += 1;
                continue;
            }
            _ => {}
        }
        let key = if let Some((s, next)) = string_literal(chars, i) {
            i = next;
            s
        } else {
            let start = i;
            while chars.get(i).is_some_and(|c| is_ident(*c)) {
                i += 1;
            }
            if i == start {
                // Spread or computed key: not a literal.
                i = skip_value(chars, i + 1);
                continue;
            }
            chars[start..i].iter().collect()
        };
        i = skip_ws(chars, i);
        if chars.get(i) != Some(&':') {
            // Shorthand `{ path }`: the value is a variable, not a literal.
            continue;
        }
        i = skip_ws(chars, i + 1);
        let end = skip_value(chars, i);
        let target = match key.as_str() {
            "path" | "file_path" | "filePath" => Some("path"),
            "command" => Some("command"),
            "argv" => Some("argv"),
            "query" | "pattern" => Some("query"),
            "report_id" | "report_ref" | "skill" | "draft_id" | "source_ref" => Some("ref"),
            _ => None,
        };
        if let Some(target) = target {
            if target == "argv" {
                if chars.get(i) == Some(&'[') {
                    let mut words = vec![];
                    let mut j = skip_ws(chars, i + 1);
                    while let Some((word, next)) = string_literal(chars, j) {
                        words.push(Value::String(word));
                        j = skip_ws(chars, next);
                        if chars.get(j) == Some(&',') {
                            j = skip_ws(chars, j + 1);
                        }
                    }
                    if chars.get(j) == Some(&']') {
                        if let Some(text) = argv_text(&words) {
                            out.insert("command".into(), json!(clip(&text)));
                        }
                    }
                }
            } else if let Some((text, next)) = string_literal(chars, i) {
                if skip_ws(chars, next) >= end && !text.trim().is_empty() {
                    out.insert(target.into(), json!(clip(&text)));
                }
            }
        }
        i = end;
    }
    out
}

/// Calls named in a script: `tools.<server>.<tool>(` with their literal arguments, or the
/// code-mode discovery helper `search({ query: "..." })`. Not evaluated: a call behind a
/// condition may not have run, so these are labels, not receipts.
pub(crate) fn parse_script(code: &str) -> Vec<Value> {
    let chars: Vec<char> = code.chars().take(MAX_SCAN).collect();
    let mut out: Vec<Value> = vec![];
    let word = |i: usize, w: &str| -> bool {
        let n = w.chars().count();
        chars.len() >= i + n
            && chars[i..i + n].iter().copied().eq(w.chars())
            && (i == 0 || !(is_ident(chars[i - 1]) || chars[i - 1] == '.'))
    };
    let ident = |mut i: usize| -> Option<(String, usize)> {
        let start = i;
        while chars.get(i).is_some_and(|c| is_ident(*c)) {
            i += 1;
        }
        (i > start).then(|| (chars[start..i].iter().collect(), i))
    };
    let mut i = 0;
    while i < chars.len() && out.len() < MAX_CALLS {
        // Strings and comments hold no calls of the script's own.
        match chars[i] {
            '"' | '\'' | '`' => {
                i = string_literal(&chars, i).map_or(i + 1, |(_, next)| next);
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            _ => {}
        }
        let mut found: Option<(String, String, usize)> = None;
        if word(i, "tools") {
            let j = skip_ws(&chars, i + 5);
            if chars.get(j) == Some(&'.') {
                if let Some((server, j)) = ident(skip_ws(&chars, j + 1)) {
                    let j = skip_ws(&chars, j);
                    if chars.get(j) == Some(&'.') {
                        if let Some((tool, j)) = ident(skip_ws(&chars, j + 1)) {
                            let j = skip_ws(&chars, j);
                            if chars.get(j) == Some(&'(') {
                                found = Some((server, tool, j + 1));
                            }
                        }
                    }
                }
            }
        } else if word(i, "search") {
            let j = skip_ws(&chars, i + 6);
            if chars.get(j) == Some(&'(') {
                found = Some((String::new(), "tools_discover".into(), j + 1));
            }
        }
        let Some((server, tool, after)) = found else {
            i += 1;
            continue;
        };
        let at = skip_ws(&chars, after);
        let args = if chars.get(at) == Some(&'{') {
            literal_arguments(&chars, at)
        } else {
            Map::new()
        };
        let mut call = Map::new();
        call.insert("tool".into(), json!(tool));
        if !server.is_empty() && server != "cortex" {
            call.insert("server".into(), json!(server));
        }
        call.insert("source".into(), json!("script"));
        call.extend(args);
        let call = Value::Object(call);
        if out.last() != Some(&call) {
            out.push(call);
        }
        i = after;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_calls_are_named_with_their_literal_arguments() {
        let code = r#"
            const a = await tools.cortex.project_read({ path: "src/a.rs", limit: 40 });
            const b = await tools.cortex.project_search({query: 'fn main', path: dir});
            // await tools.cortex.project_delete({ path: "no.txt" });
            const c = await tools . cortex . command_run({ argv: ["cargo", "test", "-p", "x y"] });
            const d = await tools.cortex.read_report({ report_id: "r_0123456789ab" });
            const e = await tools.codebase.search_code({ pattern: `a${1}` });
        "#;
        let calls = parse_script(code);
        let tools: Vec<_> = calls.iter().map(|c| c["tool"].as_str().unwrap()).collect();
        assert_eq!(
            tools,
            [
                "project_read",
                "project_search",
                "command_run",
                "read_report",
                "search_code"
            ]
        );
        assert_eq!(calls[0]["path"], "src/a.rs");
        assert_eq!(calls[1]["query"], "fn main");
        assert!(
            calls[1].get("path").is_none(),
            "a variable is not a literal"
        );
        assert_eq!(calls[2]["command"], "cargo test -p 'x y'");
        assert_eq!(calls[3]["ref"], "r_0123456789ab");
        assert_eq!(calls[4]["server"], "codebase");
        assert!(calls[4].get("query").is_none());
    }

    #[test]
    fn a_pure_script_names_no_call() {
        assert!(parse_script("const x = [1,2,3].map(n => n * 2);\nreturn x;").is_empty());
        assert!(
            parse_script("const s = 'tools.cortex.project_read({})'; return s.search('x');")
                .is_empty()
        );
    }

    #[test]
    fn the_discovery_helper_is_named() {
        let calls = parse_script(
            r#"const found = await search({query: "read_capsule", limit: 10}); return found;"#,
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["tool"], "tools_discover");
        assert_eq!(calls[0]["query"], "read_capsule");
    }

    fn runtime() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE acp_host_sessions(session_id TEXT, task_id TEXT);
             CREATE TABLE host_transcript(session_id TEXT, kind TEXT, message_id TEXT);
             CREATE TABLE trusted_channels(task_id TEXT,attempt_id TEXT,assignment_id TEXT,role TEXT,channel_id TEXT);
             INSERT INTO trusted_channels VALUES ('r','xa_1','a','worker','ch_1');
             CREATE TABLE host_updates(session_id TEXT, seq INTEGER, update_json TEXT, created_at TEXT);
             CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, actor TEXT, payload_json TEXT, created_at TEXT);
             CREATE INDEX runtime_events_finished_ref ON runtime_events(task_id,json_extract(payload_json,'$.receipt.tool_call_ref'),id) WHERE type='NATIVE_COMMAND_FINISHED';
             INSERT INTO acp_host_sessions VALUES ('s','r');
             INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
              ('r','NATIVE_SESSION_CONFIGURED','x','{\"channel_id\":\"ch_1\",\"engine_session_ref\":\"native:xa_1:ses_x\"}','2026-12-10T22:00:00+00:00'),
              ('r','NATIVE_COMMAND_STARTED','x','{\"channel_id\":\"ch_1\",\"ref\":\"native-command:a\",\"argv\":null}','2026-12-10T22:00:02+00:00'),
              ('r','NATIVE_COMMAND_FINISHED','x','{\"receipt\":{\"tool_call_ref\":\"native-command:a\",\"argv\":[\"git\",\"status\",\"--short\"]}}','2026-12-10T22:00:03+00:00'),
              ('r','REPORT_PAGE_READ','x','{\"channel_id\":\"ch_1\",\"report_id\":\"r_aaaaaaaaaaaa\"}','2026-12-10T22:00:04+00:00'),
              ('r','NATIVE_PROJECT_WRITTEN','x','{\"channel_id\":\"ch_1\",\"operation\":\"project_edit\",\"path\":\"src/a.rs\"}','2026-12-10T22:00:05+00:00'),
              ('r','NATIVE_COMMAND_STARTED','x','{\"channel_id\":\"ch_other\",\"ref\":\"native-command:z\",\"argv\":[\"rm\"]}','2026-12-10T22:00:05+00:00'),
              ('r','NATIVE_COMMAND_STARTED','x','{\"channel_id\":\"ch_1\",\"ref\":\"native-command:late\",\"argv\":[\"after\"]}','2026-12-10T22:00:30+00:00');",
        )
        .unwrap();
        db.execute_batch(crate::store::schema::READ_INDEXES)
            .unwrap();
        for (seq, at, status) in [
            (1, "2026-12-10T22:00:01+00:00", "pending"),
            (2, "2026-12-10T22:00:06+00:00", "completed"),
        ] {
            db.execute(
                "INSERT INTO host_updates VALUES ('s',?,?,?)",
                (
                    seq,
                    format!("{{\"toolCallId\":\"xa_1:call-1\",\"status\":\"{status}\"}}"),
                    at,
                ),
            )
            .unwrap();
        }
        db
    }

    fn step(code: &str) -> Value {
        json!({"kind":"other","title":"worker-code-reviewer: execute","status":"completed",
            "toolCallId":"xa_1:call-1","rawInput":{"code":code}})
    }

    #[test]
    fn runtime_calls_on_the_channel_inside_the_step_are_linked_in_order() {
        let db = runtime();
        let u = step("const r = await tools.cortex.project_read({ path: \"b.txt\" });\nawait tools.cortex.command_run({ argv: [\"git\", \"status\", \"--short\"] });");
        assert!(is_script(&u));
        let calls = calls(&db, "s", &u);
        let shown: Vec<String> = calls
            .iter()
            .map(|c| {
                format!(
                    "{}:{}",
                    c["tool"].as_str().unwrap(),
                    c["command"]
                        .as_str()
                        .or(c["ref"].as_str())
                        .or(c["path"].as_str())
                        .unwrap_or("")
                )
            })
            .collect();
        // Linked first (commands, reports, writes), then the unrecorded tool named in the script;
        // the script's own command_run mention is dropped because the runtime's event stands for it.
        assert_eq!(
            shown,
            [
                "command_run:git status --short",
                "read_report:r_aaaaaaaaaaaa",
                "project_edit:src/a.rs",
                "project_read:b.txt"
            ]
        );
        assert_eq!(calls[0]["source"], "linked");
        assert_eq!(calls[0]["toolCallRef"], "native-command:a");
        assert_eq!(calls[3]["source"], "script");
    }

    #[test]
    fn code_mode_uses_channel_time_range_and_exact_attempt() {
        let db = runtime();
        for (sql, expected) in [
            (CHANNEL_SQL, "trusted_channels_by_worker_attempt"),
            (EVENTS_SQL, "runtime_events_code_mode"),
        ] {
            let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let args = vec![rusqlite::types::Value::Null; stmt.parameter_count()];
            let plan = stmt
                .query_map(rusqlite::params_from_iter(args), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(plan.contains(expected) && !plan.contains("SCAN "), "{plan}");
            if sql == EVENTS_SQL {
                assert!(plan.contains("created_at>? AND created_at<?"), "{plan}");
            } else {
                assert!(
                    plan.contains("runtime_events_configured_channel (task_id=? AND <expr>=?)"),
                    "{plan}"
                );
            }
        }
        let mut u = step("");
        u["status"] = json!("pending");
        u["rawInput"] =
            json!({"input":{"code":"await tools.cortex.project_search({query:'abc'})"}});
        let linked = calls(&db, "s", &u);
        assert_eq!(linked.len(), 4);
        assert_eq!(linked[3]["query"], "abc");
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.engine_session_ref','native:xaX1:ses_x') WHERE type='NATIVE_SESSION_CONFIGURED'", []).unwrap();
        assert_eq!(calls(&db, "s", &u).len(), 1);
        db.execute("DROP INDEX runtime_events_code_mode", [])
            .unwrap();
        assert_eq!(calls(&db, "s", &u)[0]["source"], "script");
    }

    #[test]
    fn a_script_nothing_could_be_linked_to_falls_back_to_its_literal_calls() {
        let db = Connection::open_in_memory().unwrap();
        let u = step("await tools.cortex.project_read({ path: \"only.txt\" });");
        let calls = calls(&db, "s", &u);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["path"], "only.txt");
    }

    #[test]
    fn a_script_with_no_call_has_none_and_is_still_a_script() {
        let db = Connection::open_in_memory().unwrap();
        let u = step("return [1,2,3].reduce((a, b) => a + b, 0);");
        assert!(is_script(&u));
        assert!(calls(&db, "s", &u).is_empty());
        let native = json!({"kind":"execute","title":"worker-x: execute"});
        assert!(!is_script(&native), "a native shell call is not a wrapper");
    }
}

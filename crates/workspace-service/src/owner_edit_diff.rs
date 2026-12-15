//! An owner reads one successful project write by receipt. Checkout contents are never a historical source.
use cortex_core::{store::journal, CoreError, CoreResult, Store};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const PATCH_BYTES: usize = 2 * 1024 * 1024;
const PAGE_BYTES: usize = 24 * 1024;
const MAX_LINE: usize = 6000;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Patch {
    lines: Vec<String>,
    partial: bool,
    kind: String,
}

fn public_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains(['\\', '\0'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !crate::native_command_sandbox::policy::private(part.as_ref())
        })
}

struct Builder {
    patch: Patch,
    bytes: usize,
}
impl Builder {
    fn new(kind: &str) -> Self {
        Self {
            patch: Patch {
                kind: kind.into(),
                ..Default::default()
            },
            bytes: 0,
        }
    }
    fn line(&mut self, prefix: &str, text: &str) {
        if self.bytes >= PATCH_BYTES {
            self.patch.partial = true;
            return;
        }
        let mut line = format!("{prefix}{text}");
        if line.len() > MAX_LINE {
            line.truncate(line.floor_char_boundary(MAX_LINE));
            line.push('…');
            self.patch.partial = true;
        }
        self.bytes += line.len() + 1;
        self.patch.lines.push(line);
    }
    fn change(&mut self, old: &str, new: &str, replacement: Option<usize>) {
        if old == new {
            return;
        }
        // Redact the complete operand before cutting it into lines, including multiline private keys.
        let old = crate::machine::redact_display_text(old);
        let new = crate::machine::redact_display_text(new);
        if old == new {
            self.line("", "@@ Change hidden by credential masking @@");
            return;
        }
        let a: Vec<_> = old.split_inclusive('\n').collect();
        let b: Vec<_> = new.split_inclusive('\n').collect();
        let head = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
        let tail = a[head..]
            .iter()
            .rev()
            .zip(b[head..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        if head == a.len() && head == b.len() {
            return;
        }
        let start = head.saturating_sub(3);
        let end_a = a.len() - tail;
        let end_b = b.len() - tail;
        let context = tail.min(3);
        let label = match replacement {
            Some(n) => format!("@@ Replacement {n} @@"),
            None => format!(
                "@@ -{},{} +{},{} @@",
                if a.is_empty() { 0 } else { start + 1 },
                end_a + context - start,
                if b.is_empty() { 0 } else { start + 1 },
                end_b + context - start
            ),
        };
        self.line("", &label);
        for (prefix, span) in [
            (" ", &a[start..head]),
            ("-", &a[head..end_a]),
            ("+", &b[head..end_b]),
            (" ", &a[end_a..end_a + context]),
        ] {
            for text in span {
                self.line(prefix, text.trim_end_matches('\n'));
                if replacement.is_none() && !text.ends_with('\n') {
                    self.line("", "\\ No newline at end of file");
                }
            }
        }
    }
}

pub(crate) fn save_patch(path: &str, old: &str, new: &str) -> Option<Patch> {
    if !public_path(path) || old.contains('\0') || new.contains('\0') {
        return None;
    }
    let mut patch = Builder::new("patch");
    patch.change(old, new, None);
    Some(patch.patch)
}

fn replacements(args: &Value, digest: &str, key: &str, path: &str) -> Option<Patch> {
    if args["path"] != path
        || args["request_key"] != key
        || crate::native_project::digest(&serde_json::to_vec(&json!(["project_edit", args])).ok()?)
            != digest
    {
        return None;
    }
    let mut p = Builder::new("replacements");
    for (i, e) in args["edits"].as_array()?.iter().enumerate() {
        let (old, new) = (e["old_string"].as_str()?, e["new_string"].as_str()?);
        if e["replace_all"] == true {
            p.line("", "All matching occurrences");
        }
        p.change(old, new, Some(i + 1));
    }
    Some(p.patch)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Read {
    task_id: String,
    path: String,
    event_id: Option<i64>,
    attempt_id: Option<String>,
    call_id: Option<String>,
    offset: Option<usize>,
}
fn missing() -> CoreError {
    CoreError::Refused("edit_receipt_unavailable")
}

fn edit_arguments(
    db: &Connection,
    session: &str,
    seq: i64,
    raw: String,
) -> CoreResult<Option<Value>> {
    let raw = journal::resolve(db, session, seq, "update", raw)?;
    if raw.len() > PATCH_BYTES {
        return Ok(None);
    }
    let mut update: Value = serde_json::from_str(&raw)?;
    Ok(update
        .pointer_mut("/rawInput/arguments")
        .filter(|args| args.is_object())
        .map(Value::take))
}

pub(crate) fn read(store: &Store, project: &str, params: &Value) -> CoreResult<Value> {
    let request: Read = serde_json::from_value(params.clone()).map_err(|_| missing())?;
    if !public_path(&request.path) || request.task_id.is_empty() || request.task_id.len() > 256 {
        return Err(missing());
    }
    let patch = match store.read(|db| load(db, project, &request)) {
        Err(CoreError::Refused("edit_receipt_unavailable")) => None,
        result => result?,
    };
    let Some(patch) = patch else {
        return Ok(json!({"kind":"unavailable","lines":[],"nextOffset":null,"partial":false}));
    };
    let start = request.offset.unwrap_or(0);
    if start > patch.lines.len() {
        return Err(missing());
    }
    let mut end = start;
    let mut size = 0;
    for line in patch.lines[start..].iter().take(100) {
        if end > start && size + line.len() > PAGE_BYTES {
            break;
        }
        size += line.len();
        end += 1;
    }
    Ok(
        json!({"kind":patch.kind,"lines":&patch.lines[start..end],"nextOffset":(end<patch.lines.len()).then_some(end),"partial":patch.partial}),
    )
}

fn load(db: &Connection, project: &str, p: &Read) -> CoreResult<Option<Patch>> {
    let (attempt, call) = match (&p.attempt_id, p.event_id, &p.call_id) {
        (Some(a), Some(n), None) if n > 0 => (a.as_str(), None),
        (None, None, Some(c)) if c.len() <= 1024 => {
            (c.split_once(':').ok_or_else(missing)?.0, Some(c.as_str()))
        }
        _ => return Err(missing()),
    };
    if attempt.is_empty() || attempt.len() > 256 {
        return Err(missing());
    }
    let mut q=db.prepare("SELECT x.acp_session_id,c.task_id,c.channel_id FROM workspace_tasks t
        JOIN workspace_executions x ON x.task_id=t.task_id JOIN trusted_channels c ON c.task_id=x.runtime_task_id
        WHERE t.task_id=?1 AND t.project_id=?2 AND c.attempt_id=?3 LIMIT 2")?;
    let bindings = q
        .query_map((&p.task_id, project, attempt), |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let [(session, task, channel)] = bindings.as_slice() else {
        return Err(missing());
    };
    let mut call_args = None;
    if let (Some(call), Some(session)) = (call, session.as_deref()) {
        let updates = cortex_core::store::journal::tool_updates(db)?;
        let mut q = db.prepare(&format!(
            "SELECT seq,update_json FROM {updates}
            WHERE session_id=?1 AND json_valid(update_json) AND tool_call_id=?2
              AND json_extract(update_json,'$.rawInput.arguments.path')=?3
              AND json_type(update_json,'$.rawInput.arguments.request_key')='text'"
        ))?;
        let mut rows = q.query((session, call, &p.path))?;
        while let Some(row) = rows.next()? {
            call_args = edit_arguments(db, session, row.get(0)?, row.get(1)?)?
                .filter(|args| args["path"] == p.path && args["request_key"].is_string());
            if call_args.is_some() {
                break;
            }
        }
    }
    let call_key = call_args.as_ref().and_then(|v| v["request_key"].as_str());
    if call.is_some() && call_key.is_none() {
        return Err(missing());
    }
    let mut q=db.prepare("SELECT r.request_key,r.operation,r.digest,json_extract(r.result_json,'$.ownerPatch'),
            json_extract(r.result_json,'$.reply.structuredContent.diff'),json_extract(r.result_json,'$.reply.structuredContent.diff_truncated')
        FROM runtime_events w JOIN runtime_requests r ON r.task_id=w.task_id AND r.actor=?2 AND r.request_key=json_extract(w.payload_json,'$.request_key')
        WHERE w.task_id=?1 AND w.type='NATIVE_PROJECT_WRITTEN' AND json_extract(w.payload_json,'$.channel_id')=?2 AND json_extract(w.payload_json,'$.path')=?3
          AND ((?4 IS NOT NULL AND w.id=?4) OR (?5 IS NOT NULL AND r.request_key=?5)) AND r.operation IN ('project_edit','project_write')
          AND json_extract(r.result_json,'$.complete')=1 AND json_extract(r.result_json,'$.reply.structuredContent.outcome')='written'
          AND json_extract(r.result_json,'$.reply.structuredContent.path')=?3 AND json_extract(r.result_json,'$.reply.structuredContent.sha256')=json_extract(w.payload_json,'$.sha256')
          AND coalesce(json_extract(r.result_json,'$.reply.structuredContent.encoding'),'utf8')='utf8' LIMIT 2")?;
    let records = q
        .query_map(params![task, channel, p.path, p.event_id, call_key], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<bool>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let [(key, op, digest, stored, diff, truncated)] = records.as_slice() else {
        return Err(missing());
    };
    if let Some(args) = &call_args {
        if crate::native_project::digest(&serde_json::to_vec(&json!([op, args]))?) != *digest {
            return Err(missing());
        }
    }
    if let Some(raw) = stored {
        return Ok(Some(serde_json::from_str(raw)?));
    }
    if let (Some(raw), Some(false)) = (diff, truncated) {
        let lines = crate::native_owner_controls::edit_hunk(raw);
        if !lines.is_empty() {
            return Ok(Some(Patch {
                lines,
                kind: "patch".into(),
                partial: false,
            }));
        }
    }
    if op != "project_edit" {
        return Ok(None);
    }
    if p.path == ".gitignore" {
        return Ok(None);
    } // A writer may also append the store exclusion.
    find_arguments(db, task, attempt, key, digest, call)?.map_or(Ok(None), |args| {
        Ok(replacements(&args, digest, key, &p.path))
    })
}

// A retained native input is reusable only when its canonical digest identifies the exact request.
fn find_arguments(
    db: &Connection,
    task: &str,
    attempt: &str,
    key: &str,
    digest: &str,
    call: Option<&str>,
) -> CoreResult<Option<Value>> {
    let updates = cortex_core::store::journal::tool_updates(db)?;
    let mut q = db.prepare(&format!(
        "SELECT h.session_id,h.seq,h.update_json
        FROM workspace_executions x JOIN {updates} h ON h.session_id=x.acp_session_id
        WHERE x.runtime_task_id=?1 AND json_valid(h.update_json)
          AND h.tool_call_id>=?2 AND h.tool_call_id<?3
          AND json_extract(h.update_json,'$.rawInput.arguments.request_key')=?4
          AND (?5 IS NULL OR h.tool_call_id=?5)"
    ))?;
    let mut rows = q.query(params![
        task,
        format!("{attempt}:"),
        format!("{attempt};"),
        key,
        call
    ])?;
    let mut candidates = 0;
    while let Some(row) = rows.next()? {
        let session: String = row.get(0)?;
        let Some(args) = edit_arguments(db, &session, row.get(1)?, row.get(2)?)?
            .filter(|args| args["request_key"] == key)
        else {
            continue;
        };
        if crate::native_project::digest(&serde_json::to_vec(&json!(["project_edit", &args]))?)
            == digest
        {
            return Ok(Some(args));
        }
        candidates += 1;
        if candidates == 8 {
            break;
        }
    }
    Ok(None)
}

pub(crate) fn retained_edit_input(
    store: &Store,
    identity: &cortex_core::channels::Identity,
    key: &str,
    digest: &str,
) -> bool {
    store
        .read(|db| {
            Ok(find_arguments(db, &identity.task, &identity.attempt, key, digest, None)?.is_some())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_write_previews_include_new_files_multiple_edits_and_bounded_lines() {
        let first = save_patch("src/a", "", "alpha\nbeta\n").unwrap();
        let second = save_patch("src/a", "alpha\nbeta\n", "alpha\ngamma\n").unwrap();
        assert_eq!(first.lines, ["@@ -0,0 +1,2 @@", "+alpha", "+beta"]);
        assert_eq!(
            second.lines,
            ["@@ -1,2 +1,2 @@", " alpha", "-beta", "+gamma"]
        );
        assert!(!first.partial);
        assert!(save_patch(".env", "", "secret").is_none());
        let private = save_patch(
            "src/a",
            "",
            "-----BEGIN PRIVATE KEY-----\nsecret body\n-----END PRIVATE KEY-----",
        )
        .unwrap();
        assert!(!private.lines.join("\n").contains("secret body"));
        assert!(save_patch("../outside", "", "secret").is_none());
        assert!(save_patch("a", "", &"x".repeat(9000)).unwrap().partial);
    }

    #[test]
    fn successful_legacy_replacements_bind_path_project_attempt_and_exact_request_digest() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE workspace_tasks(project_id,task_id);
            INSERT INTO workspace_tasks VALUES ('project','task');
            CREATE TABLE workspace_executions(task_id,runtime_task_id,acp_session_id);
            INSERT INTO workspace_executions VALUES ('task','run','session');
            CREATE TABLE trusted_channels(task_id,channel_id,attempt_id);
            INSERT INTO trusted_channels VALUES ('run','channel','attempt');
            CREATE TABLE runtime_events(id,type,task_id,payload_json);
            CREATE TABLE runtime_requests(task_id,actor,operation,request_key,digest,result_json);
            CREATE TABLE host_updates(session_id,seq,update_json);",
        )
        .unwrap();
        let mut req = Read {
            task_id: "task".into(),
            path: "src/a".into(),
            attempt_id: Some("attempt".into()),
            event_id: Some(1),
            call_id: None,
            offset: None,
        };
        for id in [1i64, 2] {
            let key = format!("k{id}");
            let args = json!({"path":"src/a","request_key":key,"edits":[{"old_string":"old","new_string":format!("new{id}")}]});
            let digest = crate::native_project::digest(
                &serde_json::to_vec(&json!(["project_edit", args])).unwrap(),
            );
            let sha = format!("{id:064x}");
            db.execute(
                "INSERT INTO runtime_events VALUES (?1,'NATIVE_PROJECT_WRITTEN','run',?2)",
                params![
                    id,
                    json!({"request_key":key,"channel_id":"channel","path":"src/a","sha256":sha})
                        .to_string()
                ],
            )
            .unwrap();
            db.execute("INSERT INTO runtime_requests VALUES ('run','channel','project_edit',?1,?2,?3)",params![key,digest,json!({"complete":true,"reply":{"structuredContent":{"outcome":"written","path":"src/a","sha256":sha,"diff":"---","diff_truncated":true}}}).to_string()]).unwrap();
            db.execute(
                "INSERT INTO host_updates VALUES ('session',?1,?2)",
                params![
                    id,
                    json!({"toolCallId":format!("attempt:edit{id}"),"rawInput":{"arguments":args}})
                        .to_string(),
                ],
            )
            .unwrap();
            req.event_id = Some(id);
            let result = load(&db, "project", &req).unwrap().unwrap();
            assert_eq!(result.lines.last().unwrap(), &format!("+new{id}"));
        }
        assert!(load(&db, "wrong", &req).is_err());
        req.path = "src/b".into();
        assert!(load(&db, "project", &req).is_err());
        req.path = "src/a".into();
        req.attempt_id = None;
        req.event_id = None;
        req.call_id = Some("attempt:edit1".into());
        assert_eq!(
            load(&db, "project", &req)
                .unwrap()
                .unwrap()
                .lines
                .last()
                .unwrap(),
            "+new1"
        );
        db.execute(
            "UPDATE runtime_requests SET digest='other' WHERE request_key='k1'",
            [],
        )
        .unwrap();
        assert!(load(&db, "project", &req).is_err());
        req.call_id = Some("other:edit2".into());
        assert!(load(&db, "project", &req).is_err());
    }
}

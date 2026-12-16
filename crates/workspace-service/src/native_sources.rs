//! Task-bound source reads matching the retained source-ref and byte-page contracts.
use base64::Engine;
use cortex_core::{channels::Identity, CoreError, CoreResult, Store};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
pub(super) fn supports(n: &str) -> bool {
    matches!(n, "list_sources" | "read_source")
}
pub(super) fn reply(v: Value) -> Value {
    json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v,"isError":false})
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
const ANSWER_FILTER: &str =
    "task_id=?1 AND status='answered' AND answer_source IN ('text','elicitation')
    AND answer_text IS NOT NULL AND dedup_key NOT GLOB 'native_permission:*'";
const INDEX_LIMIT: u64 = 8;
const SOURCE_ANSWER_PREVIEW_LIMIT: i64 = 200;

fn questions(
    db: &Connection,
    i: &Identity,
    id: Option<&str>,
    limit: i64,
) -> CoreResult<Vec<Value>> {
    let selection = if id.is_some() {
        "AND id=?2"
    } else {
        "AND ?2 IS NULL"
    };
    let question_text = cortex_core::lifecycle::waits::question_text_sql();
    let text_columns = if id.is_some() {
        format!("{question_text},answer_text")
    } else {
        format!("substr({question_text},1,1000),substr(answer_text,1,1000)")
    };
    let mut records=db.prepare(&format!("SELECT id,{text_columns},answer_source,created_at,answered_at,options_json,assignment_ref,dedup_key,
            length({question_text})>1000,length(answer_text)>1000 FROM pending_questions WHERE {ANSWER_FILTER} {selection} ORDER BY created_at,id LIMIT ?3"))?
            .query_map((&i.task,id,limit),|r|{
                let id:String=r.get(0)?;let assignment:Option<String>=r.get(7)?;let dedup:String=r.get(8)?;
                let options = r.get::<_,Option<String>>(6)?
                    .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
                    .map(|options| options.iter().filter_map(cortex_core::lifecycle::waits::option_label).map(str::to_owned).collect::<Vec<_>>());
                Ok(json!({"source_ref":format!("{id}:answer"),"question_source_ref":format!("{id}:question"),"question_id":id,"kind":"question_answer",
                    "question_text":r.get::<_,String>(1)?,"answer_text":r.get::<_,String>(2)?,"answer_source":r.get::<_,String>(3)?,
                    "question_text_truncated":r.get::<_,bool>(9)?,"answer_text_truncated":r.get::<_,bool>(10)?,
                    "asked_at":r.get::<_,String>(4)?,"answered_at":r.get::<_,Option<String>>(5)?,"options":options,
                    "assignment_ref":assignment,"asked_by":if dedup.starts_with("runtime:stop:"){"runtime"}else if assignment.is_some(){"worker"}else{"coordinator"},
                    "trust_label":"user_direct","session_id":null,"origin":null,"session_binding":"unavailable","session_binding_reason":"answer_session_not_recorded"}))
            })?.collect::<Result<Vec<_>,_>>()?;
    for record in &mut records {
        let id = record["question_id"].as_str().unwrap().to_owned();
        let (dedup, authored): (String, Option<String>) = db.query_row(
            "SELECT q.dedup_key,(SELECT json_extract(e.payload_json,'$.asked_by') FROM runtime_events e
             WHERE e.task_id=q.task_id AND e.type IN ('USER_QUESTION_REQUESTED','RUNTIME_DELIVERY_INPUT_REQUESTED') AND e.actor='runtime'
               AND json_extract(e.payload_json,'$.question_id')=q.id
               AND (q.dedup_key GLOB 'obstacle:*' OR e.type='RUNTIME_DELIVERY_INPUT_REQUESTED' OR
                 (json_extract(e.payload_json,'$.asked_by')='coordinator' AND
                  (json_type(e.payload_json,'$.consultation_request')='text' OR
                   json_type(e.payload_json,'$.technical_recovery_request')='text')))
             ORDER BY e.id DESC LIMIT 1)
             FROM pending_questions q WHERE q.task_id=? AND q.id=?",
            (&i.task, &id), |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(author) = authored {
            record["asked_by"] = json!(author);
        } else if let Some(rest) = dedup
            .strip_prefix("runtime:")
            .filter(|r| !r.starts_with("stop:"))
        {
            let channel = rest.split(':').next().unwrap_or("");
            let role: Option<String> = db
                .query_row(
                    "SELECT role FROM trusted_channels WHERE channel_id=? AND task_id=?",
                    (channel, &i.task),
                    |r| r.get(0),
                )
                .optional()?;
            record["asked_by"] = json!(role
                .filter(|r| r == "worker" || r == "coordinator")
                .unwrap_or("unknown".into()));
        }
        let raw:Option<String>=db.query_row("SELECT payload_json FROM task_events WHERE task_id=? AND dedup_key=? AND event_type='progress' AND origin='runtime'",
                (&i.task,format!("question_answered:{id}")),|r|r.get(0)).optional()?;
        let session = raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["session_id"].as_str().map(str::to_owned));
        let mut session = session;
        if session.is_none() {
            let raw:Option<String>=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_QUESTION_ANSWERED' AND json_extract(payload_json,'$.question_id')=? ORDER BY id LIMIT 1",(&i.task,&id),|r|r.get(0)).optional()?;
            session = raw
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v["session_id"].as_str().map(str::to_owned));
        }
        if session.is_none() {
            for prefix in ["elicitation_answer", "cortex_answer"] {
                let origin:Option<String>=db.query_row("SELECT origin FROM task_events WHERE task_id=? AND dedup_key=? AND event_type='user_message'",
                        (&i.task,format!("{prefix}:{id}")),|r|r.get(0)).optional()?;
                if origin.is_some() {
                    session = origin;
                    break;
                }
            }
        }
        if let Some(session) = session.filter(|s| !s.is_empty()) {
            record["session_id"] = json!(session);
            record["origin"] = json!(format!("acp:{session}"));
            record["session_binding"] = json!("recorded");
            record["session_binding_reason"] = Value::Null;
        }
    }
    Ok(records)
}
fn provenance(store: &Store, i: &Identity, report: &str) -> CoreResult<(Value, Value)> {
    let message: Option<String> = store.read(|db| {
        Ok(db
            .query_row(
                "SELECT message_id FROM source_revisions WHERE task_id=? AND report_id=?",
                (&i.task, report),
                |r| r.get(0),
            )
            .optional()?)
    })?;
    Ok(message
        .and_then(|s| s.rsplit_once(':').map(|(a, b)| (json!(a), json!(b))))
        .unwrap_or((Value::Null, Value::Null)))
}
pub(super) fn encode_chunk(bytes: &[u8]) -> (String, &'static str) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), "utf-8"),
        Err(_) => (
            base64::engine::general_purpose::STANDARD.encode(bytes),
            "base64",
        ),
    }
}

fn page(meta: Value, bytes: &[u8], offset: usize, limit: usize) -> Value {
    let start = offset.min(bytes.len());
    let end = offset.saturating_add(limit).min(bytes.len());
    let window = &bytes[start..end];
    byte_page(meta, window, offset, bytes.len() as u64)
}

fn byte_page(mut meta: Value, bytes: &[u8], offset: usize, total_size: u64) -> Value {
    let (chunk, encoding) = encode_chunk(bytes);
    let end = offset.saturating_add(bytes.len());
    meta["chunk"] = json!(chunk);
    meta["encoding"] = json!(encoding);
    meta["total_size"] = json!(total_size);
    meta["offset"] = json!(offset);
    meta["next_offset"] = if (end as u64) < total_size {
        json!(end)
    } else {
        Value::Null
    };
    meta
}
fn expired(
    store: &Store,
    report: &str,
    index: i64,
    mut meta: Value,
    reason: &str,
) -> CoreResult<Value> {
    store.write(|db|{db.execute("INSERT INTO source_block_reads(report_id,block_index,observed_at,availability,reason) VALUES (?,?,?,'expired',?)",
        (report,index,cortex_core::now(),reason))?;Ok(())})?;
    meta["availability"] = json!("expired");
    meta["reason"] = json!(reason);
    meta["chunk"] = json!("");
    meta["next_offset"] = Value::Null;
    Ok(reply(meta))
}

fn answer_index(store: &Store, i: &Identity, after: i64, limit: u64) -> CoreResult<Value> {
    let limit = limit.min(INDEX_LIMIT) as usize;
    store.read(|db| {
        let mut stmt = db.prepare(&format!("SELECT rowid,id,substr(text,1,80) FROM pending_questions
            WHERE {ANSWER_FILTER} AND rowid>?2 ORDER BY rowid LIMIT ?3"))?;
        let rows = stmt.query_map((&i.task,after,limit as i64+1), |r| {
            let id:String=r.get(1)?;
            Ok((r.get::<_,i64>(0)?,json!({"question_id":id,"preview":r.get::<_,String>(2)?,
                "question_source_ref":format!("{id}:question"),"source_ref":format!("{id}:answer")})))
        })?.collect::<Result<Vec<_>,_>>()?;
        Ok(reply(json!({"answered_questions":rows.iter().take(limit).map(|r| &r.1).collect::<Vec<_>>(),
            "next_answered_after":(rows.len()>limit).then(||rows[limit-1].0)})))
    })
}

fn constraint_index(store: &Store, i: &Identity, after: &str, limit: u64) -> CoreResult<Value> {
    // IDs can collide across the event tables. Include their origin in the sort key.
    let (id, steering) = if after == "0" {
        (0, false)
    } else {
        let id = after
            .strip_suffix(":constraint")
            .ok_or(CoreError::Refused("invalid_source_ref"))?;
        constraint_id(id)?
    };
    let limit = limit.min(INDEX_LIMIT) as usize;
    store.read(|db| {
        let mut stmt = db.prepare("SELECT id,steering,kind FROM (
            SELECT id,0 AS steering,event_type AS kind FROM task_events
            WHERE task_id=?1 AND id>=?2
                AND event_type IN ('user_message','coordinator_clarification','coordinator_decision')
            UNION ALL
            SELECT id,1,'owner_steering' FROM runtime_events
            WHERE task_id=?1 AND id>=?2 AND type='USER_STEERING'
        ) WHERE (id,steering)>(?2,?3) ORDER BY id,steering LIMIT ?4")?;
        let rows = stmt.query_map((&i.task,id,steering,limit as i64+1), |r| {
            let id = r.get::<_, i64>(0)?;
            let event_id = if r.get::<_, bool>(1)? {json!(format!("steering:{id}"))} else {json!(id)};
            let prefix = event_id.as_str().map_or_else(||id.to_string(), str::to_owned);
            Ok(json!({"source_ref":format!("{prefix}:constraint"),"event_id":event_id,
                "event_type":r.get::<_,String>(2)?}))
        })?.collect::<Result<Vec<_>,_>>()?;
        Ok(reply(json!({"constraints":rows.iter().take(limit).collect::<Vec<_>>(),
            "next_constraint_after":(rows.len()>limit).then(||&rows[limit-1]["source_ref"])})))
    })
}

fn constraint_id(id: &str) -> CoreResult<(i64, bool)> {
    let steering = id.strip_prefix("steering:");
    let event_id = steering
        .unwrap_or(id)
        .parse::<i64>()
        .map_err(|_| CoreError::Refused("invalid_source_ref"))?;
    Ok((event_id, steering.is_some()))
}

use crate::native_command_credential::PublicationGuard;

pub(super) fn assignment_reference(args: &Value) -> bool {
    matches!(
        args["source_ref"]
            .as_str()
            .and_then(|r| r.split_once(':'))
            .map(|v| v.0),
        Some("plan-context" | "plan-objective" | "plan-competency")
    )
}

// One authenticated channel, at most one anonymous file per text kind.
#[derive(Default)]
pub(super) struct AssignmentFiles(
    std::sync::Mutex<std::collections::HashMap<String, AssignmentFile>>,
);
struct AssignmentFile {
    task: String,
    assignment: String,
    guard: PublicationGuard,
    meta: Value,
    file: std::fs::File,
    len: usize,
}

fn private_file(dir: &Path) -> CoreResult<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    #[cfg(target_os = "linux")]
    if let Ok(file) = options.clone().custom_flags(libc::O_TMPFILE).open(dir) {
        return Ok(file);
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!(".assignment-{}-{id}", std::process::id()));
    let file = options.create_new(true).open(&path)?;
    std::fs::remove_file(path)?;
    Ok(file)
}

impl AssignmentFiles {
    // The caller re-authenticates the live assignment on every read. A new
    // policy or a changed publication guard requires full validation again.
    fn read(
        &self,
        dir: &Path,
        i: &Identity,
        reference: &str,
        offset: usize,
        limit: usize,
        guard: PublicationGuard,
        load: impl FnOnce(&PublicationGuard) -> CoreResult<(Value, Vec<u8>)>,
    ) -> CoreResult<Value> {
        use std::io::Write;
        let assignment = i
            .assignment
            .as_deref()
            .filter(|_| i.role == "worker" && i.stage.as_deref() == Some("execution"))
            .ok_or(CoreError::Refused("unknown_source_ref"))?;
        let kind = reference
            .split_once(':')
            .ok_or(CoreError::Refused("invalid_source_ref"))?
            .0;
        let mut files = self
            .0
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        if !files.get(kind).is_some_and(|f| {
            f.task == i.task
                && f.assignment == assignment
                && f.meta["source_ref"] == reference
                && f.guard == guard
        }) {
            let (meta, bytes) = load(&guard)?;
            let mut file = private_file(dir)?;
            file.write_all(&bytes)?;
            files.insert(
                kind.into(),
                AssignmentFile {
                    task: i.task.clone(),
                    assignment: assignment.into(),
                    guard,
                    meta,
                    file,
                    len: bytes.len(),
                },
            );
        }
        let source = files
            .get_mut(kind)
            .ok_or(CoreError::Refused("unknown_source_ref"))?;
        let mut buf = vec![0; limit.min(2048).min(source.len.saturating_sub(offset))];
        if !buf.is_empty() {
            source.file.seek(SeekFrom::Start(offset as u64))?;
            source.file.read_exact(&mut buf)?;
        }
        Ok(byte_page(
            source.meta.clone(),
            &buf,
            offset,
            source.len as u64,
        ))
    }
}

fn assignment_source(
    db: &Connection,
    i: &Identity,
    reference: &str,
    check_publication: impl FnOnce(&Value) -> CoreResult<()>,
) -> CoreResult<(Value, Vec<u8>)> {
    let unknown = || CoreError::Refused("unknown_source_ref");
    let assignment = i
        .assignment
        .as_deref()
        .filter(|_| i.role == "worker" && i.stage.as_deref() == Some("execution"))
        .ok_or_else(unknown)?;
    // The active assignment binds the node. Plan amendments cannot change a
    // claimed node and the digest binds each continuation to the same bytes.
    let (kind, _) = reference
        .split_once(':')
        .ok_or(CoreError::Refused("invalid_source_ref"))?;
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT n.node_id, CASE ?3 WHEN 'plan-objective' THEN n.objective ELSE t.plan_json END
             FROM runtime_tasks t JOIN runtime_nodes n
               ON n.task_id=t.task_id AND n.revision=t.revision
             WHERE t.task_id=?1 AND n.assignment_ref=?2 AND n.stage='execution' AND n.status='running'",
            (&i.task, assignment, kind),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (node, raw) = row.ok_or_else(unknown)?;
    let raw = raw.ok_or_else(unknown)?;
    use cortex_core::assignment_brief::{
        competency_reason_source, coordinator_context_source, execution_objective_source,
    };
    let value = if kind == "plan-objective" {
        Value::String(raw)
    } else {
        let plan: Value = serde_json::from_str(&raw)?;
        let mut route = cortex_core::lifecycle::plan::node_routing(&plan, &node);
        match kind {
            "plan-context" if route["context"].is_object() => route["context"].take(),
            "plan-competency" if route["base_sufficiency_reason"].is_string() => {
                route["base_sufficiency_reason"].take()
            }
            _ => return Err(unknown()),
        }
    };
    let body = match value.as_str() {
        Some(text) => std::borrow::Cow::Borrowed(text),
        None => std::borrow::Cow::Owned(value.to_string()),
    };
    let (actual, digest) = match kind {
        "plan-objective" => execution_objective_source(&body),
        "plan-competency" => competency_reason_source(&body),
        _ => coordinator_context_source(body.as_bytes()),
    };
    if actual != reference {
        return Err(unknown());
    }
    check_publication(&value)?;
    let meta = json!({"source_ref":reference,"kind":kind,"availability":"stored",
        "sha256":digest,"trust_label":"coordinator_context"});
    Ok((meta, body.into_owned().into_bytes()))
}

pub(super) fn execute(
    store: &Store,
    i: &Identity,
    channel: &str,
    name: &str,
    args: &Value,
    batched: bool,
    root: &Path,
    files: &AssignmentFiles,
) -> CoreResult<Value> {
    let decision = i.stage.as_deref() == Some(cortex_core::lifecycle::obstacles::DECISION_STAGE);
    if name == "list_sources" {
        let limit = args["limit"].as_u64().unwrap_or(50);
        if let Some(after) = args.get("answered_after") {
            let after = after
                .as_i64()
                .ok_or(CoreError::Refused("invalid_arguments"))?;
            return answer_index(store, i, after, limit);
        }
        if let Some(after) = args["constraint_after"].as_str() {
            return constraint_index(store, i, after, limit);
        }
        let after = args["after"].as_i64().unwrap_or(0);
        let limit = limit as usize;
        let rows=store.read(|db|Ok(db.prepare("SELECT sr.revision,sr.report_id,sr.message_id,e.updated_at FROM source_revisions sr JOIN editions e ON e.report_id=sr.report_id WHERE sr.task_id=? AND sr.revision>? ORDER BY sr.revision LIMIT ?")?
            .query_map(rusqlite::params![i.task,after,(limit+1) as i64],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?.collect::<Result<Vec<_>,_>>()?))?;
        let mut entries = Vec::new();
        for (revision, report, message, created) in rows.iter().take(limit) {
            let (origin, event) = message
                .rsplit_once(':')
                .map(|(a, b)| (json!(a), json!(b)))
                .unwrap_or((Value::Null, Value::Null));
            entries.push(json!({"source_ref":format!("{report}:-1"),"revision":revision,"kind":"text","origin":origin,"event_id":event,"trust_label":"user_direct","created_at":created}));
            let blocks=store.read(|db|Ok(db.prepare("SELECT block_index,kind,mime,name,uri,availability,reason,trust_label,sha256,size_bytes,created_at FROM source_blocks WHERE task_id=? AND report_id=? ORDER BY block_index")?
                .query_map((&i.task,report),|r|Ok(json!({"source_ref":format!("{report}:{}",r.get::<_,i64>(0)?),"revision":revision,
                    "origin":origin,"event_id":event,"kind":r.get::<_,String>(1)?,"mime":r.get::<_,Option<String>>(2)?,"name":r.get::<_,Option<String>>(3)?,"uri":r.get::<_,Option<String>>(4)?,
                    "availability":r.get::<_,String>(5)?,"reason":r.get::<_,Option<String>>(6)?,"trust_label":r.get::<_,String>(7)?,"sha256":r.get::<_,Option<String>>(8)?,"size_bytes":r.get::<_,Option<i64>>(9)?,"created_at":r.get::<_,String>(10)?})))?.collect::<Result<Vec<_>,_>>()?))?;
            entries.extend(blocks);
        }
        let (answers, total) = store.read(|db| {
            let answers = questions(db, i, None, SOURCE_ANSWER_PREVIEW_LIMIT)?;
            let total: i64 = db.query_row(
                &format!("SELECT count(*) FROM pending_questions WHERE {ANSWER_FILTER}"),
                [&i.task],
                |r| r.get(0),
            )?;
            Ok((answers, total))
        })?;
        let result = json!({"entries":entries,"next_cursor":if rows.len()>limit{rows[limit-1].0}else{after},
            "answered_questions":answers,"answered_questions_total":total,"answered_questions_complete":total<=answers.len() as i64});
        return Ok(reply(if batched {
            result
        } else {
            crate::native_commands::defer_json(store, i, result)?
        }));
    }
    let reference = args["source_ref"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_source_ref"))?;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"].as_u64().unwrap_or(65536) as usize;
    if assignment_reference(args) {
        let guard = PublicationGuard::load(root)?;
        return files
            .read(
                &store.key().directory(),
                i,
                reference,
                offset,
                limit,
                guard,
                |guard| {
                    store.read(|db| assignment_source(db, i, reference, |value| guard.check(value)))
                },
            )
            .map(reply);
    }
    if decision {
        if let Some((id, field @ ("answer" | "question"))) = reference.rsplit_once(':') {
            let question_text = cortex_core::lifecycle::waits::question_text_sql();
            return store.write(|db| {
                let text:String = db.query_row(&format!("SELECT CASE ?3 WHEN 'answer' THEN answer_text ELSE {question_text} END
                    FROM pending_questions WHERE {ANSWER_FILTER} AND id=?2"), (&i.task,id,field), |r|r.get(0))
                    .optional()?.ok_or(CoreError::Refused("unknown_source_ref"))?;
                let digest = hash(text.as_bytes());
                let meta = json!({"source_ref":reference,"question_id":id,"kind":field,"availability":"stored",
                    "sha256":digest,"trust_label":if field=="answer" {"user_direct"} else {"runtime_recorded"}});
                // Keep individual responses small and preserve split UTF-8 bytes losslessly.
                let limit = limit.min(2048);
                let result = page(meta,text.as_bytes(),offset,limit);
                if !batched && offset <= text.len() {
                    cortex_core::recovery_context::decision_source_page_tx(db,&i.task,channel,reference,&digest,
                        offset,offset.saturating_add(limit).min(text.len()))?;
                }
                Ok(reply(result))
            });
        }
    }
    if let Some((id, field @ ("answer" | "question"))) = reference.rsplit_once(':') {
        let mut q = store
            .read(|db| questions(db, i, Some(id), 1))?
            .pop()
            .ok_or(CoreError::Refused("unknown_source_ref"))?;
        let Value::Object(ref mut metadata) = q else {
            unreachable!("question record is an object")
        };
        let answer = metadata.remove("answer_text").unwrap();
        let question = metadata.remove("question_text").unwrap();
        metadata.remove("answer_text_truncated");
        metadata.remove("question_text_truncated");
        metadata.remove("options");
        let bytes = if field == "answer" {
            &answer
        } else {
            &question
        }
        .as_str()
        .unwrap()
        .as_bytes();
        q["source_ref"] = json!(reference);
        if field == "question" {
            q["kind"] = json!("question");
            q["trust_label"] = json!("runtime_recorded");
        }
        q["block_index"] = Value::Null;
        q["availability"] = json!("stored");
        q["reason"] = Value::Null;
        q["sha256"] = json!(hash(bytes));
        return Ok(reply(page(q, bytes, offset, limit)));
    }
    // A constraint omitted from a recovery capsule stays readable in full.
    if let Some(id) = reference.strip_suffix(":constraint") {
        // Capsule IDs namespace runtime steering events separately from task events.
        let (event_id, steering) = constraint_id(id)?;
        let query = if steering {
            "SELECT 'owner_steering',json_object('text',json_extract(payload_json,'$.text')),
                    created_at,'owner' FROM runtime_events
             WHERE task_id=? AND id=? AND type='USER_STEERING'"
        } else {
            "SELECT event_type,payload_json,created_at,origin FROM task_events
             WHERE task_id=? AND id=?
             AND event_type IN ('user_message','coordinator_clarification','coordinator_decision')"
        };
        let row: Option<(String, String, String, String)> = store.read(|db| {
            Ok(db
                .query_row(query, (&i.task, event_id), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()?)
        })?;
        let (kind, payload, created, origin) =
            row.ok_or(CoreError::Refused("unknown_source_ref"))?;
        let payload: Value = serde_json::from_str(&payload)?;
        let bytes = match payload["text"].as_str() {
            Some(text) => text.as_bytes().to_vec(),
            None => payload.to_string().into_bytes(),
        };
        let meta = json!({"source_ref":reference,"block_index":null,"kind":"constraint","event_type":kind,
            "event_id":if steering{json!(id)}else{json!(event_id)},"origin":origin,"created_at":created,
            "trust_label":if matches!(kind.as_str(),"user_message" | "owner_steering"){"user_direct"}else{"runtime_recorded"},
            "availability":"stored","reason":null,"sha256":hash(&bytes)});
        return Ok(reply(page(meta, &bytes, offset, limit)));
    }
    let (report, index) = reference
        .rsplit_once(':')
        .ok_or(CoreError::Refused("invalid_source_ref"))?;
    let index = index
        .parse::<i64>()
        .map_err(|_| CoreError::Refused("invalid_source_ref"))?;
    let (origin, event) = provenance(store, i, report)?;
    if index == -1 {
        let row:Option<(String,String,i64)>=store.read(|db|Ok(db.query_row("SELECT r.filename,e.digest,e.size_bytes FROM reports r JOIN editions e ON e.report_id=r.id JOIN source_revisions sr ON sr.report_id=r.id WHERE r.task_id=? AND r.id=? ORDER BY e.sequence DESC LIMIT 1",
            (&i.task,report),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?))?;
        let (file, expected, size) = row.ok_or(CoreError::Refused("unknown_source_ref"))?;
        if file.contains('/') || file.contains("..") {
            return Err(CoreError::Refused("source_identity_invalid"));
        }
        let mut file = cortex_core::store::locks::open_private(
            &store.key().directory().join(&i.task).join(file),
            false,
            false,
        )?;
        let (actual, count) = crate::native_commands::fingerprint(&mut file)?;
        if count as i64 != size || actual != expected {
            return Err(CoreError::Refused("source_integrity_mismatch"));
        }
        file.seek(SeekFrom::Start(offset as u64))?;
        let mut bytes = Vec::new();
        file.take(limit as u64).read_to_end(&mut bytes)?;
        let meta = json!({"source_ref":reference,"block_index":-1,"origin":origin,"event_id":event,
            "kind":"text","trust_label":"user_direct","availability":"stored","reason":null,"sha256":expected});
        return Ok(reply(byte_page(meta, &bytes, offset, count)));
    }
    let (mut meta,body)=store.read(|db|Ok(db.query_row("SELECT kind,mime,name,uri,sha256,size_bytes,availability,reason,trust_label,body_ref FROM source_blocks WHERE task_id=? AND report_id=? AND block_index=?",
        rusqlite::params![i.task,report,index],|r|Ok((json!({"source_ref":reference,"block_index":index,"origin":origin,"event_id":event,"kind":r.get::<_,String>(0)?,
            "mime":r.get::<_,Option<String>>(1)?,"name":r.get::<_,Option<String>>(2)?,"uri":r.get::<_,Option<String>>(3)?,"sha256":r.get::<_,Option<String>>(4)?,
            "total_size":r.get::<_,Option<i64>>(5)?.unwrap_or(0),"availability":r.get::<_,String>(6)?,"reason":r.get::<_,Option<String>>(7)?,"trust_label":r.get::<_,String>(8)?}),
            r.get::<_,Option<String>>(9)?)))?))?;
    meta["offset"] = json!(offset);
    meta["chunk"] = json!("");
    meta["encoding"] = json!("utf-8");
    meta["next_offset"] = Value::Null;
    if meta["availability"] != "stored" {
        if meta["availability"] == "reference_only" {
            if let Some(uri) = meta["uri"].as_str().filter(|s| s.starts_with("file:")) {
                let (availability, reason) =
                    crate::incoming_prompt::observe_reference(store.key().checkout_root(), uri);
                if availability != "reference_only" {
                    store.write(|db| { db.execute("INSERT INTO source_block_reads(report_id,block_index,observed_at,availability,reason) VALUES (?,?,?,?,?)",
                        (report,index,cortex_core::now(),availability,reason))?; Ok(()) })?;
                }
            }
        }
        return Ok(reply(meta));
    }
    let body = body.ok_or(CoreError::Refused("source_body_missing"))?;
    if body.contains('/') || body.contains("..") {
        return Err(CoreError::Refused("source_identity_invalid"));
    }
    let path = store
        .key()
        .directory()
        .join(&i.task)
        .join(".source_blocks")
        .join(body);
    let f = match cortex_core::store::locks::open_private(&path, false, false) {
        Ok(f) => f,
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return expired(store, report, index, meta, "stored_body_missing")
        }
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    f.take((cortex_core::input::MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cortex_core::input::MAX_BYTES
        || meta["sha256"] != hash(&bytes)
        || meta["total_size"] != bytes.len()
    {
        return expired(store, report, index, meta, "stored_body_changed");
    }
    if meta["kind"] == "image"
        && meta["mime"]
            .as_str()
            .is_some_and(|s| s.starts_with("image/"))
    {
        if batched {
            meta["image_deferred"] = json!(true);
            return Ok(reply(meta));
        }
        meta["encoding"] = json!("base64");
        meta["image_in_content"] = json!(true);
        let mut result = reply(meta.clone());
        result["content"].as_array_mut().unwrap().push(json!({"type":"image","mimeType":meta["mime"],"data":base64::engine::general_purpose::STANDARD.encode(bytes)}));
        return Ok(result);
    }
    Ok(reply(page(meta, &bytes, offset, limit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignment_source_pages_preserve_context_and_bind_to_the_execution_assignment() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks (task_id TEXT, revision INTEGER, plan_json TEXT);
             CREATE TABLE runtime_nodes (task_id TEXT, revision INTEGER, node_id TEXT,
               assignment_ref TEXT, stage TEXT, status TEXT, objective TEXT);
             INSERT INTO runtime_nodes VALUES
                ('task',1,'mine','my-assignment','execution','running','Mine'),
                ('task',1,'peer','peer-assignment','execution','running','Peer');",
        )
        .unwrap();
        let plan = json!({"tasks":[
            {"id":"mine","context":{"facts":["first","\0é🧪русский\n".repeat(4_000)],"decisions":["Keep it"]},"base_sufficiency_reason":"Reason"},
            {"id":"peer","context":{"facts":["first","peer fact"]}},
        ]});
        let body = plan["tasks"][0]["context"].to_string();
        let (reference, digest) =
            cortex_core::assignment_brief::coordinator_context_source(body.as_bytes());
        db.execute(
            "INSERT INTO runtime_tasks VALUES ('task',1,?)",
            [plan.to_string()],
        )
        .unwrap();
        let mut identity = Identity {
            task: "task".into(),
            attempt: "attempt".into(),
            principal: "principal".into(),
            epoch: 1,
            role: "worker".into(),
            profile: None,
            stage: Some("execution".into()),
            read_only: true,
            assignment: Some("my-assignment".into()),
            session: None,
        };
        let blocked = assignment_source(&db, &identity, &reference, |value| {
            assert_eq!(value, &plan["tasks"][0]["context"]);
            Err(CoreError::Refused("credential_in_publication"))
        });
        assert_eq!(blocked.unwrap_err().code(), "credential_in_publication");
        let allow = |_: &Value| Ok(());
        let files = AssignmentFiles::default();
        let dir = std::env::current_dir().unwrap();
        let read = |identity: &Identity, reference: &str, offset| {
            files.read(
                &dir,
                identity,
                reference,
                offset,
                65536,
                PublicationGuard::empty_for_test(),
                |_| {
                    assert_eq!(offset, 0, "continuation reloaded the full plan");
                    assignment_source(&db, identity, reference, allow)
                },
            )
        };
        let mut offset = 0;
        let mut recovered = Vec::new();
        loop {
            let result = read(&identity, &reference, offset).unwrap();
            let chunk = result["chunk"].as_str().unwrap();
            match result["encoding"].as_str().unwrap() {
                "utf-8" => recovered.extend_from_slice(chunk.as_bytes()),
                "base64" => recovered.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(chunk)
                        .unwrap(),
                ),
                encoding => panic!("unexpected source encoding {encoding}"),
            }
            assert!(recovered.len() - offset <= 2_048);
            assert_eq!(result["total_size"], body.len());
            assert_eq!(result["sha256"], digest);
            if let Some(next) = result["next_offset"].as_u64() {
                assert_eq!(next as usize, recovered.len());
                offset = next as usize;
            } else {
                break;
            }
        }
        assert_eq!(recovered, body.as_bytes());
        for (reference, expected) in [
            (
                cortex_core::assignment_brief::execution_objective_source("Mine").0,
                "Mine",
            ),
            (
                cortex_core::assignment_brief::competency_reason_source("Reason").0,
                "Reason",
            ),
        ] {
            let result = read(&identity, &reference, 0).unwrap();
            assert_eq!(result["chunk"], expected);
            assert!(result["next_offset"].is_null());
        }
        let peer_body = plan["tasks"][1]["context"].to_string();
        let (peer_reference, _) =
            cortex_core::assignment_brief::coordinator_context_source(peer_body.as_bytes());
        assert!(read(&identity, &peer_reference, 0).is_err());
        identity.assignment = Some("peer-assignment".into());
        assert!(read(&identity, &reference, 0).is_err());
        identity.assignment = Some("my-assignment".into());
        identity.stage = Some("review".into());
        assert!(read(&identity, &reference, 0).is_err());
    }

    #[test]
    fn every_utf8_split_preserves_source_digest() {
        let body = "Русский текст 🧪🙂\n".as_bytes();
        let digest = hash(body);
        for limit in 1..=body.len() {
            let mut offset = 0;
            let mut recovered = Vec::new();
            loop {
                let result = page(json!({"sha256":digest}), body, offset, limit);
                let chunk = result["chunk"].as_str().unwrap();
                match result["encoding"].as_str().unwrap() {
                    "utf-8" => recovered.extend_from_slice(chunk.as_bytes()),
                    "base64" => recovered.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(chunk)
                            .unwrap(),
                    ),
                    encoding => panic!("unexpected source encoding {encoding}"),
                }
                assert_eq!(result["offset"], offset);
                assert_eq!(result["total_size"], body.len());
                if let Some(next) = result["next_offset"].as_u64() {
                    assert_eq!(next as usize, recovered.len());
                    offset = next as usize;
                } else {
                    break;
                }
            }
            assert_eq!(hash(&recovered), digest);
        }
    }
}

//! A repair step or check must not become an independent goal merely because
//! a replacement plan names it. A missed owner result can still be recovered.
use crate::{
    error::refuse,
    input::MAX_BYTES,
    store::{database_path, locks},
    CoreResult,
};
use rusqlite::Connection;
use serde_json::Value;
use std::{collections::BTreeSet, io::Read, path::Path};

const REQUIRED: &str = "plan_outcome_owner_source_required";

pub(super) fn require_owner_additions(
    db: &Connection,
    task: &str,
    previous: &Value,
    next: &Value,
) -> CoreResult<()> {
    let Some(prior) = previous["outcomes"].as_array().filter(|a| !a.is_empty()) else {
        return Ok(()); // A legacy plan has no baseline yet.
    };
    let added: Vec<_> = next["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| !prior.iter().any(|old| old["id"] == o["id"]))
        .collect();
    if added.is_empty() {
        return Ok(());
    }
    // A restart, retry or resume alone does not change the owner's request.
    let changed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
         AND e.type IN ('TASK_REOPENED','USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','OWNER_DECISION_ANSWERED')
         AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND actor='runtime'
            AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED')),0)
         AND (e.type IN ('TASK_REOPENED','USER_STEERING') OR EXISTS(
            SELECT 1 FROM pending_questions q WHERE q.task_id=e.task_id
            AND q.id=json_extract(e.payload_json,'$.question_id') AND q.status='answered'
            AND q.answer_source IN ('text','elicitation'))))",
        [task], |row| row.get(0))?;
    if changed {
        return Ok(());
    }

    let mut missing = BTreeSet::new();
    for outcome in added {
        let statement = outcome["statement"].as_str().unwrap_or_default().trim();
        if statement.is_empty()
            || prior
                .iter()
                .any(|o| o["statement"].as_str().map(str::trim) == Some(statement))
            || !missing.insert(statement)
        {
            return refuse(REQUIRED);
        }
    }

    // Match each whole statement inside one direct input. Never concatenate
    // separate messages or match a question, report, file name or preview.
    let mut query = db.prepare(
        "SELECT goal FROM runtime_tasks WHERE task_id=?1
         UNION ALL SELECT json_extract(payload_json,'$.text') FROM runtime_events
            WHERE task_id=?1 AND actor='runtime' AND type='USER_STEERING' AND json_type(payload_json,'$.text')='text'
         UNION ALL SELECT q.answer_text FROM runtime_events e JOIN pending_questions q
            ON q.task_id=e.task_id AND q.id=json_extract(e.payload_json,'$.question_id')
            WHERE e.task_id=?1 AND e.actor='runtime' AND e.type IN ('USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','OWNER_DECISION_ANSWERED')
            AND q.status='answered' AND q.answer_source IN ('text','elicitation') AND q.answer_text IS NOT NULL")?;
    for text in query.query_map([task], |row| row.get::<_, String>(0))? {
        let text = text?;
        // Workspace moves over-limit text into a file and inserts this note.
        let inline = text
            .rsplit_once("See the attached file ")
            .filter(|(_, suffix)| suffix.starts_with("pasted-text") && suffix.ends_with(".txt."))
            .map_or(text.as_str(), |(prefix, _)| prefix);
        if inline.trim().trim_end_matches('.') != "See attached file" {
            missing.retain(|statement| !inline.contains(*statement));
        }
        if missing.is_empty() {
            return Ok(());
        }
    }
    match_attachments(db, task, &mut missing)?;
    if missing.is_empty() {
        Ok(())
    } else {
        refuse(REQUIRED)
    }
}

// The same private, digest-bound source bodies as the native prompt. Read
// only retained text, at most once per body and within the task input cap.
fn match_attachments(db: &Connection, task: &str, missing: &mut BTreeSet<&str>) -> CoreResult<()> {
    let database = database_path(db);
    let Some(root) = database.as_deref().and_then(Path::parent) else {
        return Ok(());
    };
    if task.is_empty() || task.contains('/') || matches!(task, "." | "..") {
        return Ok(());
    }
    let directory = root.join(task).join(".source_blocks");
    let mut query = db.prepare(
        "SELECT b.body_ref,b.sha256,b.size_bytes FROM source_blocks b
         JOIN source_revisions r ON r.task_id=b.task_id AND r.report_id=b.report_id
         WHERE b.task_id=? AND b.availability='stored' AND b.trust_label='user_direct'
         AND b.kind IN ('resource','text') AND b.mime LIKE 'text/%'
         AND b.body_ref=b.report_id||'_'||b.block_index||'.bin'
         AND b.size_bytes>0 AND b.sha256 IS NOT NULL",
    )?;
    let mut rows = query.query([task])?;
    let mut remaining = MAX_BYTES;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let digest: String = row.get(1)?;
        let size: i64 = row.get(2)?;
        let Ok(size) = usize::try_from(size) else {
            continue;
        };
        if size > remaining || name.contains('/') {
            break;
        }
        remaining -= size;
        if locks::private_directory(&directory, false).is_err() {
            break;
        }
        let path = directory.join(name);
        if locks::regular(&path).is_err() {
            continue;
        }
        let Ok(file) = locks::open_private(&path, false, true) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file
            .take((size + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() != size
            || crate::digest(&bytes) != digest
        {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&bytes) {
            missing.retain(|statement| !text.contains(*statement));
            if missing.is_empty() {
                break;
            }
        }
    }
    Ok(())
}

//! Channel-bound publication and bounded discovery over the existing Core domains.
//! Executed on the serial publication lane; never exposes private store paths as authority.
use cortex_core::{
    CoreError, CoreResult, Store,
    channels::{self, Credential, Identity},
    deliverables::{BoundReport, bound_report_for_consumer},
    lifecycle::{self, waits},
    store::documents::{
        Catalogue, CommittedReport, ContentPage, FileReportTarget, Publication, Publisher,
        ReportMetadata,
    },
};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn supports(name: &str) -> bool {
    matches!(
        name,
        "create_draft"
            | "draft_write"
            | "write_report"
            | "list_reports"
            | "read_report"
            | "read_draft"
            | "tools_discover"
    )
}
fn text<'a>(args: &'a Value, key: &str) -> CoreResult<&'a str> {
    args[key]
        .as_str()
        .ok_or(CoreError::Refused("invalid_arguments"))
}
pub(super) fn authenticate(store: &Store, c: &Credential, expected: &Identity) -> CoreResult<()> {
    store.read(|db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if &i != expected {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        Ok(())
    })
}
fn catalogue(i: &Identity) -> CoreResult<Vec<Value>> {
    crate::native_instructions::catalogue(&i.role, i.profile.as_deref(), i.stage.as_deref())
        .map_err(|_| CoreError::Refused("tool_profile_unavailable"))
}
pub(super) fn validate(i: &Identity, name: &str, args: &Value) -> CoreResult<()> {
    let tools = catalogue(i)?;
    let tool = tools
        .iter()
        .find(|t| t["name"] == name)
        .ok_or(CoreError::Refused("tool_refused"))?;
    cortex_engine::schema::validate(&tool["inputSchema"], args)
        .map_err(|_| CoreError::Refused("invalid_arguments"))?;
    // Redaction of newly captured native input is a distinct, unfinished domain.
    // Never accept credentials here and then silently retain them unchanged.
    if args["redact_values"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        return Err(CoreError::Refused("native_input_redaction_unavailable"));
    }
    Ok(())
}
/// The attachment descriptors (kind, type, name, size, digest, `source_ref`;
/// never bytes) of the newest source revision recorded for this document, as
/// the former runtime reported them. Only captured user input has a source
/// revision; an ordinary report or the pipeline has none, so its list is empty.
fn source_attachments(store: &Store, task: &str, report: &str) -> CoreResult<Value> {
    let raw: Option<String> = store.read(|db| {
        Ok(db
            .query_row(
                "SELECT attachments FROM source_revisions WHERE task_id=? AND report_id=? ORDER BY revision DESC LIMIT 1",
                (task, report),
                |r| r.get(0),
            )
            .optional()?)
    })?;
    Ok(raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_else(|| json!([])))
}
fn page(id_key: &str, id: &str, p: ContentPage) -> Value {
    let mut v = json!({"markdown":p.markdown,"sha256":p.sha256,
        "total_characters":p.total_characters,"next_cursor":p.next_cursor});
    v[id_key] = json!(id);
    v
}
pub(super) fn report_id(args: &Value) -> CoreResult<String> {
    if let Some(id) = args["report_id"].as_str() {
        return Ok(id.into());
    }
    let parts: Vec<_> = text(args, "cursor")?.split('.').collect();
    if parts.len() != 5
        || parts[0] != "cr"
        || parts[2].len() != 12
        || !parts[2].bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(CoreError::Refused("invalid_cursor"));
    }
    // Publisher validates the task, selected report and content fingerprint.
    Ok(format!("r_{}", parts[2]))
}

/// Project-scoped immutable catalogue. Each report keeps its producer task ID
/// so a caller can immediately open the exact document. The cursor binds the
/// caller and snapshot ceiling, while the store remains the authorization
/// boundary for the registered project.
fn project_report_list(
    store: &Store,
    i: &Identity,
    cursor: Option<&str>,
    count: usize,
) -> CoreResult<Catalogue> {
    if count == 0 || count > 100 {
        return Err(CoreError::Refused("number_out_of_bounds"));
    }
    let binding = digest(
        serde_json::to_string(&(&i.task, &i.principal, &i.attempt, i.epoch))
            .unwrap()
            .as_bytes(),
    )[..24]
        .to_owned();
    let (before, high) = if let Some(cursor) = cursor {
        let parts: Vec<_> = cursor.split('.').collect();
        if parts.len() != 4 || parts[0] != "lp" || parts[1] != binding {
            return Err(CoreError::Refused("invalid_cursor"));
        }
        let before = parts[2]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        let high = parts[3]
            .parse::<i64>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        if before < 1 || high < 0 || before > high.saturating_add(1) {
            return Err(CoreError::Refused("invalid_cursor"));
        }
        (before, high)
    } else {
        let high = store.read(|db| Ok(db.query_row(
            "SELECT coalesce(max(e.sequence),0) FROM editions e JOIN reports r ON r.id=e.report_id WHERE r.kind IN ('report','pipeline')",
            [], |r| r.get::<_, i64>(0))?))?;
        (high.saturating_add(1), high)
    };
    let rows = store.read(|db| {
        let mut stmt = db.prepare(
            "SELECT r.id,r.task_id,r.kind,e.title,e.summary,e.author,e.digest,e.size_bytes,
             coalesce(p.source_revision,0),coalesce(p.artifacts,'[]'),e.sequence
             FROM reports r JOIN editions e ON e.report_id=r.id
             LEFT JOIN report_provenance p ON p.edition_sequence=e.sequence
             WHERE r.kind IN ('report','pipeline')
               AND e.sequence=(SELECT max(sequence) FROM editions WHERE report_id=r.id AND sequence<=?)
               AND e.sequence<? ORDER BY e.sequence DESC LIMIT ?",
        )?;
        let mut rows = stmt.query((high, before, (count + 1) as i64))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?, ReportMetadata {
                report_id: row.get(0)?, kind: row.get(2)?, title: row.get(3)?, summary: row.get(4)?,
                author: row.get(5)?, sha256: row.get(6)?, size_bytes: row.get::<_, i64>(7)? as u64,
                source_revision: row.get(8)?, artifacts: serde_json::from_str(&row.get::<_, String>(9)?)?,
            }, row.get::<_, i64>(10)?));
        }
        Ok(out)
    })?;
    let more = rows.len() > count;
    let mut rows = rows;
    rows.truncate(count);
    let next_cursor = if more {
        Some(format!("lp.{binding}.{}.{}", rows.last().unwrap().3, high))
    } else {
        None
    };
    let reports = rows.into_iter().map(|(_, _, report, _)| report).collect();
    Ok(Catalogue {
        reports,
        next_cursor,
    })
}
fn discover(i: &Identity, args: &Value) -> CoreResult<Value> {
    let tools = catalogue(i)?;
    let revision = digest(&serde_json::to_vec(&tools)?);
    let binding = digest(&serde_json::to_vec(&(
        &i.task,
        &i.principal,
        &i.attempt,
        i.epoch,
    ))?);
    if let Some(name) = args["name"].as_str() {
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .ok_or(CoreError::Refused("tool_not_available"))?;
        let result = json!({"catalog_revision":revision,"tool":tool});
        return Ok(result);
    }
    let mut index = 0;
    if let Some(cursor) = args["cursor"].as_str() {
        let p: Vec<_> = cursor.split('.').collect();
        if p.len() != 4 || p[0] != "ntd1" || p[1] != &binding[..24] {
            return Err(CoreError::Refused("invalid_cursor"));
        }
        if p[2] != &revision[..24] {
            return Err(CoreError::Refused("discovery_cursor_stale"));
        }
        index = p[3]
            .parse::<usize>()
            .map_err(|_| CoreError::Refused("invalid_cursor"))?;
        if index >= tools.len() || index.to_string() != p[3] {
            return Err(CoreError::Refused("invalid_cursor"));
        }
    }
    let limit = args["limit"].as_u64().unwrap_or(20) as usize;
    let mut entries = Vec::new();
    let mut next = Value::Null;
    while index < tools.len() && entries.len() < limit {
        let t = &tools[index];
        let description = t["description"].as_str().unwrap_or("");
        let entry = json!({"name":t["name"],"title":t["title"],
            "description":description.chars().take(160).collect::<String>(),
            "description_truncated":description.chars().count()>160,
            "read_batch_supported":crate::native_batch::READS.contains(&t["name"].as_str().unwrap_or(""))});
        let candidate_next = if index + 1 < tools.len() {
            json!(format!(
                "ntd1.{}.{}.{}",
                &binding[..24],
                &revision[..24],
                index + 1
            ))
        } else {
            Value::Null
        };
        entries.push(entry);
        let candidate =
            json!({"catalog_revision":revision,"tools":entries,"next_cursor":candidate_next});
        if serde_json::to_vec(&candidate)?.len() > 16384 {
            entries.pop();
            break;
        }
        next = candidate_next;
        index += 1;
    }
    if entries.is_empty() && index < tools.len() {
        return Err(CoreError::Refused("schema_too_large"));
    }
    Ok(json!({"catalog_revision":revision,"tools":entries,"next_cursor":next}))
}
fn read_report(
    store: &Store,
    i: &Identity,
    args: &Value,
) -> CoreResult<(Value, Option<BoundReport>)> {
    let publisher = Publisher::new(store);
    let count = args["limit"]
        .as_u64()
        .unwrap_or(cortex_core::store::documents::REPORT_PAGE_CHARS as u64)
        as usize;
    let cursor = args["cursor"].as_str();
    let start = args["start"].as_u64();
    if start.is_some() && (cursor.is_some() || args["report_id"].as_str().is_none()) {
        return Err(CoreError::Refused("invalid_arguments"));
    }
    // Without report_id and cursor the read starts at the newest beginning
    // of this task's current pipeline.
    let explicit = if args.get("report_id").is_none() && args.get("cursor").is_none() {
        None
    } else {
        Some(report_id(args)?)
    };
    let (id, bound, published_task) = match store
        .file_report_target(&i.task, explicit.as_deref())?
    {
        Some((id, FileReportTarget::Found { task, .. })) if task == i.task => (id, None, None),
        Some((id, target)) => {
            // The assignment's deliverable authority is checked against the
            // channel's SQL transaction, independently of report file reads.
            let bound = store.read(|db| bound_report_for_consumer(store, db, &i.task, &id))?;
            let published_task = match target {
                FileReportTarget::Found { task, kind }
                    if bound.is_none() && matches!(kind.as_str(), "report" | "pipeline") =>
                {
                    Some(task)
                }
                _ => None,
            };
            (id, bound, published_task)
        }
        None => {
            let id = match explicit {
                Some(id) => id,
                None => store.read(|db| {
                    Ok(db.query_row(
                        "SELECT id FROM reports WHERE task_id=? AND kind='pipeline' ORDER BY rowid DESC LIMIT 1",
                        [&i.task], |r| r.get::<_, String>(0),
                    ).optional()?)
                })?.ok_or(CoreError::Refused("pipeline_missing"))?,
            };
            let (bound, published_task) =
                store.read(|db| {
                    let local: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM reports WHERE task_id=? AND id=?)",
                        (&i.task, &id),
                        |r| r.get(0),
                    )?;
                    if local {
                        return Ok((None, None));
                    }
                    let bound = bound_report_for_consumer(store, db, &i.task, &id)?;
                    if bound.is_some() {
                        return Ok((bound, None));
                    }
                    let task = db.query_row(
                    "SELECT task_id FROM reports WHERE id=? AND kind IN ('report','pipeline')",
                    [&id], |r| r.get::<_, String>(0),
                ).optional()?;
                    Ok((None, task))
                })?;
            (id, bound, published_task)
        }
    };
    let report_task = bound
        .as_ref()
        .map(|report| report.task_id.as_str())
        .or(published_task.as_deref())
        .unwrap_or(i.task.as_str());
    let recover = start.is_none() && bound.is_none() && published_task.is_none();
    let mut value = if let Some((metadata, page)) =
        store.file_report_page(report_task, &id, recover, (cursor, start, count))?
    {
        if bound.as_ref().is_some_and(|b| page.sha256 != b.sha256) {
            return Err(CoreError::Refused("deliverable_binding_changed"));
        }
        direct_report_page_value(&id, page, metadata)?
    } else {
        let (page, sequence) = if recover {
            publisher.read_report_edition(report_task, &id, cursor, count)?
        } else {
            publisher.committed_report_page(report_task, &id, cursor, start, count)?
        };
        if bound.as_ref().is_some_and(|b| page.sha256 != b.sha256) {
            return Err(CoreError::Refused("deliverable_binding_changed"));
        }
        let mut value = published_report_value(store, report_task, &id, page, sequence)?;
        value["source_attachments"] = source_attachments(store, report_task, &id)?;
        value
    };
    if bound.is_none() && published_task.is_some() {
        value["_external_report"] = json!(true);
    }
    Ok((value, bound))
}

pub(super) fn direct_report_page_value(
    id: &str,
    page: ContentPage,
    report: CommittedReport,
) -> CoreResult<Value> {
    let mut value = published_report_page_value(
        &report.task_id,
        id,
        page,
        json!({
            "title": report.title,
            "summary": report.summary,
            "author": report.author,
            "kind": report.kind,
            "size_bytes": report.size_bytes,
            "source_revision": report.source_revision,
            "artifacts": report.artifacts_json,
            "created_at": report.created_at,
            "updated_at": report.updated_at,
        }),
    )?;
    value["source_attachments"] = serde_json::from_str(&report.source_attachments)?;
    Ok(value)
}

pub(super) fn published_report_value(
    store: &Store,
    task: &str,
    id: &str,
    content: ContentPage,
    sequence: i64,
) -> CoreResult<Value> {
    let metadata = store.read(|db| {
        Ok(db.query_row(
            "SELECT e.title,e.summary,e.author,r.kind,e.size_bytes,
            coalesce(p.source_revision,0),coalesce(p.artifacts,'[]'),r.created_at,e.updated_at
            FROM reports r JOIN editions e ON e.report_id=r.id
            LEFT JOIN report_provenance p ON p.edition_sequence=e.sequence
            WHERE r.id=? AND r.task_id=? AND e.sequence=?",
            (id, task, sequence),
            |r| {
                Ok(json!({"title":r.get::<_,String>(0)?,
                "summary":r.get::<_,String>(1)?,"author":r.get::<_,String>(2)?,
                "kind":r.get::<_,String>(3)?,"size_bytes":r.get::<_,i64>(4)?,
                "source_revision":r.get::<_,i64>(5)?,
                "artifacts":r.get::<_,String>(6)?,
                "created_at":r.get::<_,String>(7)?,
                "updated_at":r.get::<_,String>(8)?}))
            },
        )?)
    })?;
    published_report_page_value(task, id, content, metadata)
}

pub(super) fn published_report_page_value(
    task: &str,
    id: &str,
    content: ContentPage,
    metadata: Value,
) -> CoreResult<Value> {
    let total = content.total_characters as u64;
    let end = content
        .next_cursor
        .as_deref()
        .map(cortex_core::store::documents::report_cursor_offset)
        .transpose()?
        .unwrap_or(total);
    let start = end
        .checked_sub(content.markdown.chars().count() as u64)
        .ok_or(CoreError::Refused("invalid_cursor"))?;
    let remaining = total
        .checked_sub(end)
        .ok_or(CoreError::Refused("invalid_cursor"))?;
    let mut value = page("report_id", id, content);
    value["start_character"] = json!(start);
    value["end_character"] = json!(end);
    value["remaining_characters"] = json!(remaining);
    if !matches!(metadata["kind"].as_str(), Some("report" | "pipeline")) {
        return Err(CoreError::Refused("use_read_source"));
    }
    value["task_id"] = json!(task);
    for (k, v) in metadata.as_object().unwrap() {
        value[k] = v.clone();
    }
    value["artifacts"] = serde_json::from_str(text(&metadata, "artifacts")?)?;
    if let Some(note) = ["markdown", "summary"].iter().find_map(|&key| {
        value[key]
            .as_str()
            .and_then(cortex_core::lifecycle::worker_checks::command_citation_guidance)
    }) {
        value["command_citations"] = json!(note);
    }
    Ok(value)
}
fn read(store: &Store, i: &Identity, name: &str, args: &Value) -> CoreResult<Value> {
    let publisher = Publisher::new(store);
    let count = args["limit"]
        .as_u64()
        .unwrap_or(if name == "list_reports" { 25 } else { 4000 }) as usize;
    let cursor = args["cursor"].as_str();
    match name {
        "read_draft" => {
            let id = text(args, "draft_id")?;
            let mut value = page(
                "draft_id",
                id,
                publisher.read_draft(&i.task, &i.principal, id, cursor, count)?,
            );
            let (path,kind,template)=store.read(|db|Ok(db.query_row(
                "SELECT path,kind,template FROM drafts WHERE id=? AND task_id=? AND owner_thread_id=?",
                (id,&i.task,&i.principal),|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?))?;
            value["draft_path"] = json!(path);
            value["kind"] = json!(kind);
            value["template"] = json!(template);
            Ok(value)
        }
        "list_reports" => {
            let project_scope = args["scope"].as_str() == Some("project");
            let binding = digest(&serde_json::to_vec(&(
                &i.task,
                &i.principal,
                &i.attempt,
                i.epoch,
            ))?);
            let (metadata, reports_cursor) = if let Some((rows, next)) = store
                .file_report_catalogue(
                    (!project_scope).then_some(i.task.as_str()),
                    &binding[..24],
                    cursor,
                    count,
                )? {
                let mut metadata = Vec::with_capacity(rows.len());
                for (report, latest_updated) in rows {
                    let mut value = serde_json::to_value(report.metadata()?)?;
                    if project_scope {
                        value["task_id"] = json!(report.task_id);
                    }
                    value["created_at"] = json!(report.created_at);
                    value["updated_at"] = json!(latest_updated);
                    value["source_attachments"] = serde_json::from_str(&report.source_attachments)?;
                    metadata.push(value);
                }
                (json!(metadata), next)
            } else {
                let reports = if project_scope {
                    project_report_list(store, i, cursor, count)?
                } else {
                    publisher.list(&i.task, cursor, count)?
                };
                let mut metadata = serde_json::to_value(&reports.reports)?;
                for report in metadata.as_array_mut().unwrap() {
                    let (report_task_owned, created, updated) = store.read(|db| Ok(db.query_row(
                    "SELECT r.task_id,r.created_at,e.updated_at FROM reports r JOIN editions e ON e.report_id=r.id
                     WHERE r.id=? ORDER BY e.sequence DESC LIMIT 1",
                    [text(report, "report_id")?], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?))?;
                    let report_task = report_task_owned.as_str();
                    if project_scope {
                        report["task_id"] = json!(report_task);
                    }
                    report["created_at"] = json!(created);
                    report["updated_at"] = json!(updated);
                    let attachments =
                        source_attachments(store, report_task, text(report, "report_id")?)?;
                    report["source_attachments"] = attachments;
                }
                (metadata, reports.next_cursor)
            };
            let drafts = publisher.own_drafts(
                &i.task,
                &i.principal,
                args["drafts_after"].as_str().unwrap_or(""),
                count,
            )?;
            let more_drafts = drafts.len() == count
                && !publisher
                    .own_drafts(&i.task, &i.principal, drafts.last().unwrap(), 1)?
                    .is_empty();
            let drafts_next = if more_drafts {
                drafts.last().cloned()
            } else {
                None
            };
            let mut own_drafts = Vec::new();
            for id in &drafts {
                own_drafts.push(store.read(|db|Ok(db.query_row(
                    "SELECT path,kind,template,created_at FROM drafts WHERE id=? AND task_id=? AND owner_thread_id=?",
                    (id,&i.task,&i.principal),|r|Ok(json!({"draft_id":id,
                        "draft_path":r.get::<_,String>(0)?,"kind":r.get::<_,String>(1)?,
                        "template":r.get::<_,String>(2)?,"created_at":r.get::<_,String>(3)?})))?))?);
            }
            let after = args["changes_after"].as_i64().unwrap_or(0);
            let mut changes = store.read(|db| {
                Ok(db.prepare("SELECT sequence,kind,reference,created_at FROM task_changes
                    WHERE task_id=? AND sequence>? ORDER BY sequence LIMIT ?")?
                    .query_map((&i.task,after,(count+1) as i64), |r|Ok(json!({
                        "sequence":r.get::<_,i64>(0)?,"kind":r.get::<_,String>(1)?,
                        "reference":r.get::<_,Option<String>>(2)?,"created_at":r.get::<_,String>(3)?,"observation":null})))?
                    .collect::<Result<Vec<_>,_>>()?)
            })?;
            let more_changes = changes.len() > count;
            changes.truncate(count);
            let changes_next = if more_changes {
                changes.last().unwrap()["sequence"].clone()
            } else {
                Value::Null
            };
            Ok(json!({"reports":metadata,"next_cursor":reports_cursor,
                "own_drafts":own_drafts,"drafts_next":drafts_next,
                "changes":changes,"changes_next":changes_next}))
        }
        "tools_discover" => discover(i, args),
        _ => Err(CoreError::Refused("tool_refused")),
    }
}
pub(super) fn finish(
    store: &Store,
    i: &Identity,
    name: &str,
    mut value: Value,
) -> CoreResult<Value> {
    let tools = catalogue(i)?;
    let tool = tools
        .iter()
        .find(|t| t["name"] == name)
        .ok_or(CoreError::Refused("tool_refused"))?;
    if let Some(schema) = tool.get("outputSchema") {
        let (revision,governance)=store.read(|db| {
            let revision:i64=db.query_row("SELECT coalesce(max(revision),0) FROM source_revisions WHERE task_id=?",
                [&i.task],|r|r.get(0))?;
            let governance=db.query_row("SELECT id,mode,report_id FROM governance WHERE task_id=? ORDER BY rowid DESC LIMIT 1",
                [&i.task],|r|Ok(json!({"status":"selected","governance_id":r.get::<_,String>(0)?,
                    "mode":r.get::<_,String>(1)?,"report_id":r.get::<_,String>(2)?}))).optional()?
                .unwrap_or(json!({"status":"unset","governance_id":null,"mode":null,"report_id":null}));
            Ok((revision,governance))
        })?;
        value["binding"] = json!({"receipt":"channel-managed","thread_id":"channel-managed","parent_thread_id":null,"state":"cortex"});
        value["source_capture"] = json!({"status":"not_attempted","reason":"native_prompt_capture_only","revision":revision,"pending_turns":0});
        value["governance"] = governance;
        cortex_engine::schema::validate(schema, &value)
            .map_err(|_| CoreError::Refused("native_output_schema_mismatch"))?;
    }
    Ok(value)
}
/// The document tools that only read: run on the reader pool (see [`read_tool`]).
pub(super) fn read_only(name: &str) -> bool {
    matches!(
        name,
        "read_report" | "read_draft" | "list_reports" | "tools_discover"
    )
}
/// The observable, channel-bound receipt of one successful report page. Review
/// completion uses these receipts to prove that the reviewer actually consumed every
/// predecessor report through its final page; prose in the result is not evidence.
pub(super) struct PageReceipt {
    identity: Identity,
    payload: Value,
    required: bool,
}
impl PageReceipt {
    pub(super) fn required(&self) -> bool {
        self.required
    }
    /// The caller authenticated this channel inside the same transaction.
    pub(super) fn record(
        &self,
        db: &rusqlite::Transaction<'_>,
        credential: &Credential,
        current: &Identity,
    ) -> CoreResult<()> {
        if current != &self.identity || self.payload["channel_id"] != credential.channel_id {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        if self.required {
            let duplicate: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='REPORT_PAGE_READ'
                 AND actor='runtime' AND payload_json=?)",
                (&current.task, self.payload.to_string()), |r| r.get(0),
            )?;
            if duplicate {
                return Ok(());
            }
        }
        cortex_core::lifecycle::event_tx(
            db,
            &current.task,
            "REPORT_PAGE_READ",
            self.payload.clone(),
        )?;
        Ok(())
    }
}
/// Resolve a published report in the Workspace without turning a background
/// read into evidence for the caller's task. Both execution lanes call here.
pub(super) fn workspace_read_tool(
    store: &Store,
    state: Option<&std::path::Path>,
    c: &Credential,
    i: &Identity,
    name: &str,
    args: &Value,
) -> CoreResult<(Value, Option<PageReceipt>)> {
    if name != "read_report" {
        return read_tool(store, c, i, name, args);
    }
    let project = args["project_id"].as_str();
    let explicit_foreign = if let Some(project) = project {
        authenticate(store, c, i)?;
        validate(i, name, args)?;
        if args["report_id"].is_null() && args["cursor"].is_null() {
            return Err(CoreError::Refused("invalid_arguments"));
        }
        !match store.file_report_project(project, &crate::actor())? {
            Some(matches) => matches,
            None => store.read(|db| Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_projects WHERE project_id=? AND project_root=? AND activated_by=?)",
                (project, store.key().checkout_root().to_str(), crate::actor()), |r| r.get::<_, bool>(0),
            )?))?,
        }
    } else {
        false
    };
    if !explicit_foreign {
        match read_tool(store, c, i, name, args) {
            Err(e) if e.code() == "not_found" && state.is_some() && project.is_none() => {}
            other => return other,
        }
    }
    let state = state.ok_or(CoreError::Refused("related_workspace_registry_unavailable"))?;
    let value = crate::native_related::read_report_content(store, state, i, args)?;
    authenticate(store, c, i)?;
    Ok((finish(store, i, name, value)?, None))
}

/// An authenticated, schema-checked read tool, with no write of its own: the reply
/// before any oversized-output deferral, and the page receipt the caller records
/// (`read_report`). On a reader-pool store, an operation that needs a write (a crash
/// reconciliation of a publication) refuses `storage_read_lane` and is repeated on
/// the writer, where repeating it is harmless.
pub(super) fn read_tool(
    store: &Store,
    c: &Credential,
    i: &Identity,
    name: &str,
    args: &Value,
) -> CoreResult<(Value, Option<PageReceipt>)> {
    authenticate(store, c, i)?;
    validate(i, name, args)?;
    let (mut value, bound) = if name == "read_report" {
        read_report(store, i, args)?
    } else {
        (read(store, i, name, args)?, None)
    };
    let external_report = value
        .as_object_mut()
        .and_then(|v| v.remove("_external_report"))
        .is_some();
    let value = finish(store, i, name, value)?;
    store.read(|db| {
        let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if &current != i {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        if let Some(bound) = &bound {
            let current = bound_report_for_consumer(store, db, &i.task, &bound.report_id)?;
            if current.as_ref() != Some(bound) {
                return Err(CoreError::Refused("deliverable_binding_changed"));
            }
        }
        Ok(())
    })?;
    let report_id = value["report_id"].as_str().unwrap_or_default();
    let required = name == "read_report"
        && bound.is_none()
        && i.assignment
            .as_deref()
            .map(|assignment| {
                store.read(|db| {
                    if i.stage.as_deref() == Some("review") {
                        let reports = cortex_core::assignment_brief::review_reports_for_assignment(
                            db, &i.task, assignment,
                        )?;
                        Ok(reports["required"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|report| report["report_id"] == report_id))
                    } else {
                        Ok(
                            cortex_core::required_reports::for_assignment(db, &i.task, assignment)?
                                .iter()
                                .any(|report| report["report_id"] == report_id),
                        )
                    }
                })
            })
            .transpose()?
            .unwrap_or(false);
    if required && serde_json::to_vec(&value)?.len() > 32768 {
        return Err(CoreError::Refused("required_report_page_too_large"));
    }
    let receipt = (name == "read_report" && !report_id.is_empty() && !external_report).then(|| {
        let mut payload = json!({
            "channel_id": c.channel_id,
            "assignment_ref": i.assignment,
            "attempt": i.attempt,
            "report_id": report_id,
            "cursor": args["cursor"],
            "next_cursor": value["next_cursor"],
            "sha256": value["sha256"],
            "start_character": value["start_character"],
            "end_character": value["end_character"],
            "required_inline": required,
            "total_characters": value["total_characters"]
        });
        if let Some(bound) = bound {
            payload["report_task_id"] = json!(bound.task_id);
        }
        PageReceipt {
            identity: i.clone(),
            required,
            payload,
        }
    });
    Ok((value, receipt))
}
/// Authenticated, schema-checked operation; no filesystem effect crosses a SQL transaction.
pub(super) fn worker_outputs(
    db: &rusqlite::Connection,
    i: &Identity,
) -> CoreResult<Option<Vec<cortex_core::deliverables::Output>>> {
    if i.stage.as_deref() != Some("execution") {
        return Ok(None);
    }
    let (revision, node): (i64, String) = db.query_row(
        "SELECT n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision",
        (&i.task, &i.assignment),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    cortex_core::deliverables::check_replacement_base(db, &i.task, revision, &node)?;
    cortex_core::deliverables::assigned_outputs(db, &i.task, revision, &node)
}

pub(super) fn execute(
    store: &Store,
    c: &Credential,
    i: &Identity,
    name: &str,
    args: &Value,
) -> CoreResult<Value> {
    if read_only(name) {
        return execute_read(store, c, i, name, args, false);
    }
    authenticate(store, c, i)?;
    validate(i, name, args)?;
    if let Some((language, field)) = store.read(|db| {
        crate::native_publication_language::live_mismatch(db, i, &c.channel_id, name, args)
    })? {
        return Ok(crate::native_publication_language::reply(language, &field));
    }
    let generated = crate::identity()?;
    let key = args["request_key"].as_str().unwrap_or(&generated);
    let mut fresh = false;
    let intent = store
        .write(|db| {
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if &current != i {
                return Err(CoreError::Refused("channel_identity_changed"));
            }
            if let Some(a) = &i.assignment {
                waits::check_mutation_tx(db, &i.task, a)?;
            }
            if name == "write_report" {
                if let Some(owned) = worker_outputs(db, i)? {
                    let empty = json!([]);
                    let artifacts = args.get("artifacts").unwrap_or(&empty);
                    match cortex_core::deliverables::check_output_set(&owned, artifacts, true) {
                        Err(CoreError::Refused("deliverable_output_wrong_node")) => {
                            let assignment = i
                                .assignment
                                .as_deref()
                                .ok_or(CoreError::Refused("assignment_required"))?;
                            // A runtime-created review repair of a typed-output producer
                            // holds that producer's authority for the exact outputs it
                            // publishes (verified lineage); every other claim is refused.
                            if cortex_core::lifecycle::review::resolve_repair_output_authority(
                                db, &i.task, assignment, artifacts,
                            )? {
                                let resolved = worker_outputs(db, i)?.unwrap_or_default();
                                cortex_core::deliverables::check_output_set(
                                    &resolved, artifacts, true,
                                )?;
                            } else {
                                cortex_core::deliverables::record_ownership_conflict(
                                    db, &i.task, assignment, &owned, artifacts,
                                )?;
                                return Ok(None);
                            }
                        }
                        result => result?,
                    }
                }
                let typed: Vec<_> = args["artifacts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|a| a.get("kind").is_some())
                    .map(|a| {
                        cortex_core::deliverables::artifact(a)
                            .ok_or(CoreError::Refused("invalid_deliverable_artifact"))
                    })
                    .collect::<Result<_, _>>()?;
                if !typed.is_empty() {
                    if i.role != "worker" || i.stage.as_deref() != Some("execution") {
                        return Err(CoreError::Refused("deliverable_publication_not_expected"));
                    }
                    let contract = cortex_core::deliverables::runtime_contract(db, &i.task)?
                        .ok_or(CoreError::Refused("deliverable_not_declared"))?;
                    let declared = cortex_core::deliverables::outputs(&contract)
                        .ok_or(CoreError::Refused("invalid_deliverable_contract"))?;
                    if typed.iter().any(|v| !declared.contains(v)) {
                        return Err(CoreError::Refused("deliverable_not_declared"));
                    }
                }
            }
            let intent =
                lifecycle::request_tx(db, &i.task, &c.channel_id, key, name, args, || {
                    fresh = true;
                    let revision: i64 = db.query_row(
                        "SELECT coalesce(max(revision),0)
                FROM source_revisions WHERE task_id=?",
                        [&i.task],
                        |r| r.get(0),
                    )?;
                    Ok(json!({"status":"pending","source_revision":revision}))
                })?;
            if name == "draft_write"
                && intent["status"] == "pending"
                && intent["settled"] != true
                && !cortex_core::store::documents::draft_marker_matches(
                    text(args, "draft_id")?,
                    text(args, "content")?,
                )
            {
                // request_tx matched the entire original payload on replay. Its marker
                // could never have passed Publisher's check, even on the older runtime.
                return reject_draft_write_tx(
                    db,
                    &i.task,
                    &c.channel_id,
                    key,
                    intent,
                    "draft_marker_missing",
                )
                .map(Some);
            }
            Ok(Some(intent))
        })?
        .ok_or(CoreError::Refused("deliverable_output_wrong_node"))?;
    if name == "draft_write" && intent["status"] == "refused" {
        if let Some(code) = draft_prewrite_refusal(intent["failure"].as_str().unwrap_or_default()) {
            return Err(CoreError::Refused(code));
        }
    }
    if intent["status"] == "complete" {
        let mut result = intent["result"].clone();
        if result.get("replayed").is_some() {
            result["replayed"] = json!(true);
        }
        return finish(store, i, name, result);
    }
    // A draft replacement may have happened before a crash. Never overwrite a
    // newer draft by replaying an ambiguous write; keep the intent for diagnosis.
    if !fresh && name == "draft_write" {
        return Err(CoreError::Refused("native_draft_write_outcome_unknown"));
    }
    let publisher = Publisher::new(store);
    let result = match name {
        "create_draft" => {
            let d = publisher.create_draft(&i.task, &i.principal, text(args, "template")?, key)?;
            let markers: Vec<_> = d
                .markdown
                .lines()
                .filter(|s| {
                    s.starts_with("<!--") && s.ends_with("-->")
                        || s.starts_with("{{") && s.ends_with("}}")
                })
                .collect();
            json!({"draft_id":d.draft_id,"draft_path":d.draft_path,"kind":d.kind,
                "template":args["template"],"markdown":d.markdown,
                "required_first_line":d.markdown.lines().next().unwrap_or(""),
                "edit_instruction":"Fill this owned draft with draft_write. Preserve required_first_line, replace every listed placeholder and retain complete UTF-8 Markdown. The runtime owns pipeline editions.",
                "replaceable_markers":markers,"required_replacement_count":markers.len(),
                "total_characters":d.markdown.chars().count(),"sha256":digest(d.markdown.as_bytes()),
                "replayed":!fresh})
        }
        "draft_write" => {
            if let Err(error) = publisher.write_draft(
                &i.task,
                &i.principal,
                text(args, "draft_id")?,
                text(args, "content")?,
            ) {
                if let Some(code) = draft_prewrite_refusal(error.code()) {
                    store.write(|db| {
                        reject_draft_write_tx(db, &i.task, &c.channel_id, key, intent, code)
                    })?;
                }
                return Err(error);
            }
            json!({"draft_id":args["draft_id"],"outcome":"written"})
        }
        "write_report" => {
            let id = text(args, "draft_id")?;
            let revision = args["source_revision"].as_i64().unwrap_or(store.read(|db| {
                Ok(db.query_row(
                    "SELECT source_revision FROM draft_revisions WHERE draft_id=?",
                    [id],
                    |r| r.get(0),
                )?)
            })?);
            serde_json::to_value(publisher.publish_checked(
                &i.task,
                &i.principal,
                id,
                key,
                Publication {
                    title: text(args, "title")?,
                    summary: text(args, "summary")?,
                    author: text(args, "author")?,
                    source_revision: revision,
                    artifacts: args.get("artifacts").cloned().unwrap_or(json!([])),
                },
                |markdown| {
                    use crate::native_publication_language::{REPORT_LANGUAGE, obvious_mismatch};
                    if obvious_mismatch(REPORT_LANGUAGE, markdown) {
                        return Err(CoreError::Refused("publication_language_mismatch"));
                    }
                    Ok(())
                },
            )?)?
        }
        _ => return Err(CoreError::Refused("tool_refused")),
    };
    let mut result = result;
    if name == "write_report" {
        result["summary"] = args["summary"].clone();
        result["replayed"] = json!(!fresh);
    }
    let result = finish(store, i, name, result)?;
    store.write(|db| {
        let current = channels::authenticate(db,&c.channel_id,c.secret(),true)?;
        if &current != i { return Err(CoreError::Refused("channel_identity_changed")); }
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=?",
            (json!({"status":"complete","complete":true,"result":result}).to_string(),&i.task,&c.channel_id,key))?;
        lifecycle::event_tx(db,&i.task,"NATIVE_DOCUMENT_TOOL",json!({
            "name":name,"channel_id":c.channel_id,"request_key":key}))?;
        Ok(())
    })?;
    Ok(result)
}

/// A stored request digest binds the complete input even when its channel has since
/// been revoked. Incomplete display updates cannot supply this proof.
pub(super) fn reconcile_legacy_draft_writes(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> CoreResult<()> {
    let updates = cortex_core::store::journal::tool_updates(db)?;
    let mut rows = db.prepare(
        &format!("SELECT q.actor,q.request_key,q.digest,q.result_json,u.session_id,u.seq,u.update_json
         FROM runtime_requests q JOIN trusted_channels c ON c.channel_id=q.actor AND c.task_id=q.task_id
         JOIN acp_host_sessions s ON s.task_id=q.task_id
         JOIN {updates} u ON u.session_id=s.session_id AND json_valid(u.update_json)
            AND u.tool_call_id >= c.attempt_id||':'
            AND u.tool_call_id < c.attempt_id||';'
         WHERE q.task_id=? AND q.operation='draft_write' AND json_extract(q.result_json,'$.status')='pending'
            AND json_extract(q.result_json,'$.settled') IS NOT 1
            AND json_extract(u.update_json,'$.rawInput.request_key')=q.request_key"))?;
    let mut proved = std::collections::BTreeMap::new();
    for row in rows.query_map([task], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?,
        ))
    })? {
        let (channel, key, expected, intent, session, seq, raw) = row?;
        let raw = cortex_core::store::journal::resolve(db, &session, seq, "update", raw)?;
        let update: Value = serde_json::from_str(&raw)?;
        let args = &update["rawInput"];
        let (Some(id), Some(content)) = (args["draft_id"].as_str(), args["content"].as_str())
        else {
            continue;
        };
        if args["request_key"] == key
            && !cortex_core::store::documents::draft_marker_matches(id, content)
            && lifecycle::request_digest("draft_write", args)? == expected
        {
            proved.insert((channel, key), intent);
        }
    }
    drop(rows);
    for ((channel, key), intent) in proved {
        reject_draft_write_tx(
            db,
            task,
            &channel,
            &key,
            serde_json::from_str(&intent)?,
            "draft_marker_missing",
        )?;
    }
    Ok(())
}

// Publisher checks ownership, publication state and the marker before opening its
// replacement file. Filesystem and database failures can follow rename.
fn draft_prewrite_refusal(code: &str) -> Option<&'static str> {
    [
        "draft_marker_missing",
        "draft_not_found",
        "draft_not_owned",
        "draft_published",
        "invalid_draft_path",
    ]
    .into_iter()
    .find(|candidate| *candidate == code)
}

fn reject_draft_write_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    mut intent: Value,
    code: &str,
) -> CoreResult<Value> {
    intent["status"] = json!("refused");
    intent["settled"] = json!(true);
    intent["failure"] = json!(code);
    intent["outcome"] = json!("not_started");
    intent["launched"] = json!(false);
    let changed = db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=? AND operation='draft_write'
        AND json_extract(result_json,'$.status')='pending' AND json_extract(result_json,'$.settled') IS NOT 1",
        (intent.to_string(),task,channel,key))?;
    if changed == 0 {
        return Err(CoreError::Refused("native_draft_write_outcome_unknown"));
    }
    lifecycle::event_tx(
        db,
        task,
        "DRAFT_WRITE_REFUSED",
        json!({"channel_id":channel,"request_key":key,"code":code}),
    )?;
    Ok(intent)
}

pub(super) fn execute_read(
    store: &Store,
    c: &Credential,
    i: &Identity,
    name: &str,
    args: &Value,
    batched: bool,
) -> CoreResult<Value> {
    execute_workspace_read(store, None, c, i, name, args, batched)
}

pub(super) fn execute_workspace_read(
    store: &Store,
    state: Option<&std::path::Path>,
    c: &Credential,
    i: &Identity,
    name: &str,
    args: &Value,
    batched: bool,
) -> CoreResult<Value> {
    let (value, receipt) = workspace_read_tool(store, state, c, i, name, args)?;
    if let Some(receipt) = receipt {
        if receipt.required() && batched {
            return Err(CoreError::Refused("required_report_direct_read"));
        }
        store.write(|db| {
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            receipt.record(db, c, &current)
        })?;
    }
    if batched {
        Ok(value)
    } else {
        crate::native_commands::defer_json(store, i, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn identity() -> Identity {
        Identity {
            read_only: false,
            task: "t".into(),
            attempt: "a".into(),
            principal: "p".into(),
            epoch: 1,
            role: "coordinator".into(),
            profile: Some("orchestrator".into()),
            stage: None,
            assignment: None,
            session: Some("s".into()),
        }
    }
    #[test]
    fn narrowed_discovery_never_recommends_an_unoffered_batch_member() {
        for stage in [
            "technical_recovery",
            "active_steering",
            "owner_decision",
            "handoff",
        ] {
            let mut i = identity();
            i.stage = Some(stage.into());
            let reply = discover(&i, &json!({"name":"read_batch"})).unwrap();
            let batch = &reply["tool"];
            assert!(!batch.to_string().contains("read_large_output"), "{stage}");
            let items = &batch["inputSchema"]["properties"]["calls"]["items"];
            for name in items["properties"]["tool"]["enum"].as_array().unwrap() {
                let direct = discover(&i, &json!({"name":name})).unwrap();
                let branch = items["allOf"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|b| b["if"]["properties"]["tool"]["enum"][0] == *name)
                    .unwrap();
                assert_eq!(
                    branch["then"]["properties"]["arguments"],
                    direct["tool"]["inputSchema"]
                );
            }
        }
    }

    #[test]
    fn discovery_pages_are_complete_channel_bound_and_match_effective_records() {
        let i = identity();
        let expected = catalogue(&i).unwrap();
        let mut names = Vec::new();
        let mut args = json!({"limit":1});
        let first = discover(&i, &args).unwrap();
        let first_cursor = first["next_cursor"].as_str().unwrap().to_owned();
        loop {
            let page = discover(&i, &args).unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= 16384);
            for t in page["tools"].as_array().unwrap() {
                names.push(t["name"].clone());
                let exact = discover(&i, &json!({"name":t["name"]})).unwrap();
                assert_eq!(
                    exact["tool"],
                    *expected.iter().find(|e| e["name"] == t["name"]).unwrap()
                );
                assert!(
                    serde_json::to_vec(&exact).unwrap().len() <= 32768,
                    "{} {}",
                    t["name"],
                    serde_json::to_vec(&exact).unwrap().len()
                );
            }
            let Some(next) = page["next_cursor"].as_str() else {
                break;
            };
            args = json!({"limit":1,"cursor":next});
        }
        assert_eq!(
            names,
            expected
                .iter()
                .map(|t| t["name"].clone())
                .collect::<Vec<_>>()
        );
        let mut other = i.clone();
        other.attempt = "other".into();
        assert_eq!(
            discover(&other, &json!({"cursor":first_cursor}))
                .unwrap_err()
                .code(),
            "invalid_cursor"
        );
        let stale = first_cursor
            .split('.')
            .enumerate()
            .map(|(n, s)| {
                if n == 2 {
                    "000000000000000000000000"
                } else {
                    s
                }
            })
            .collect::<Vec<_>>()
            .join(".");
        assert_eq!(
            discover(&i, &json!({"cursor":stale})).unwrap_err().code(),
            "discovery_cursor_stale"
        );
        assert!(discover(&i, &json!({"name":"command_run"})).is_err());
    }

    #[test]
    fn published_report_from_another_task_is_readable_in_the_same_project_store() {
        let tmp =
            std::env::temp_dir().join(format!("cross-task-report-{}", crate::identity().unwrap()));
        std::fs::create_dir(&tmp).unwrap();
        let key = cortex_core::ProjectKey::new(&tmp, cortex_core::StoreChannel::Dev).unwrap();
        let store = Store::open(key, cortex_core::OpenMode::Initialize).unwrap();
        let machine = cortex_core::lifecycle::TaskMachine::new(&store);
        machine.create("t", "reader", "owner").unwrap();
        machine.create("other", "producer", "owner").unwrap();
        let publisher = Publisher::new(&store);
        let draft = publisher
            .create_draft("other", "producer", "general", "report")
            .unwrap();
        let body = format!(
            "{}\n\nPublished evidence",
            draft.markdown.lines().next().unwrap()
        );
        publisher
            .write_draft("other", "producer", &draft.draft_id, &body)
            .unwrap();
        let published = publisher
            .publish(
                "other",
                "producer",
                &draft.draft_id,
                "report",
                Publication {
                    title: "Report",
                    summary: "Evidence",
                    author: "producer",
                    source_revision: 0,
                    artifacts: json!([]),
                },
            )
            .unwrap();
        let value = read_report(
            &store,
            &identity(),
            &json!({"report_id":published.report_id}),
        )
        .unwrap()
        .0;
        assert_eq!(value["markdown"].as_str().unwrap(), body);
        assert_eq!(value["task_id"], "other");

        let draft2 = publisher
            .create_draft("t", "p", "general", "report")
            .unwrap();
        let body2 = format!(
            "{}\n\nCurrent evidence",
            draft2.markdown.lines().next().unwrap()
        );
        publisher
            .write_draft("t", "p", &draft2.draft_id, &body2)
            .unwrap();
        let published2 = publisher
            .publish(
                "t",
                "p",
                &draft2.draft_id,
                "report",
                Publication {
                    title: "Current",
                    summary: "Current evidence",
                    author: "reader",
                    source_revision: 0,
                    artifacts: json!([]),
                },
            )
            .unwrap();
        let first = read(
            &store,
            &identity(),
            "list_reports",
            &json!({"scope":"project","limit":1}),
        )
        .unwrap();
        let first_reports = first["reports"].as_array().unwrap();
        assert_eq!(first_reports.len(), 1);
        assert!(first_reports[0]["task_id"].is_string());
        let cursor = first["next_cursor"].as_str().expect("second report page");
        let second = read(
            &store,
            &identity(),
            "list_reports",
            &json!({"scope":"project","limit":1,"cursor":cursor}),
        )
        .unwrap();
        assert_eq!(second["reports"].as_array().unwrap().len(), 1);
        assert_ne!(
            first_reports[0]["report_id"],
            second["reports"][0]["report_id"]
        );
        assert!(
            read(
                &store,
                &identity(),
                "list_reports",
                &json!({"scope":"project","limit":1,"cursor":"lp.invalid"})
            )
            .is_err()
        );
        assert!(published2.report_id != published.report_id);
    }
}

#[cfg(test)]
mod required_read_tests {
    use super::*;
    use cortex_core::{
        OpenMode, ProjectKey, StoreChannel, TaskState,
        lifecycle::{FoundationGuards, TaskMachine, completion, plan},
    };

    #[test]
    fn exact_required_read_survives_reopen_but_not_a_replacement_attempt() {
        required_read_submission(false);
    }

    #[test]
    fn repeated_unread_refusal_discloses_only_verified_gaps_before_publication() {
        required_read_submission(true);
    }

    fn required_read_submission(repeat: bool) {
        let tmp =
            std::env::temp_dir().join(format!("required-reading-{}", crate::identity().unwrap()));
        std::fs::create_dir(&tmp).unwrap();
        let key = ProjectKey::new(&tmp, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let machine = TaskMachine::new(&store);
        let owner = machine.create("t", "Use the input", "owner").unwrap();
        machine
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let publish = |store: &Store, author: &str, text: &str| {
            let publisher = Publisher::new(store);
            let draft = publisher
                .create_draft("t", author, "general", author)
                .unwrap();
            let body = format!("{}\n\n{text}", draft.markdown.lines().next().unwrap());
            publisher
                .write_draft("t", author, &draft.draft_id, &body)
                .unwrap();
            publisher
                .publish(
                    "t",
                    author,
                    &draft.draft_id,
                    author,
                    Publication {
                        title: "Required input",
                        summary: "Observed result",
                        author,
                        source_revision: 0,
                        artifacts: json!([]),
                    },
                )
                .unwrap()
        };
        let seed = publish(&store, "seed", "Established owner input");
        let report = publish(&store, "producer", &"éЖ".repeat(2500));
        let optional = publish(&store, "optional", "Optional evidence");
        let plan = json!({
            "outcomes":[{"id":"used","statement":"The reports are used"}],
            "verification":[["test","-d","."]],
            "tasks":[
                {"id":"producer","role":"explorer","objective":"Create source data","scope":["."],"dependencies":[],"competencies":["data"]},
                {"id":"section","role":"explorer","objective":"Use part of the source","scope":["."],"dependencies":["producer"],"delivers":["used"],"competencies":["data"],
                    "required_reports":[{"from_node":"producer","section":{"start":45,"end":65}},{"report_id":seed.report_id,"sha256":seed.sha256}]},
                {"id":"whole","role":"explorer","objective":"Inspect entire source","scope":["."],"dependencies":["producer"],"competencies":["data"],
                    "required_reports":[{"from_node":"producer"},{"report_id":seed.report_id,"sha256":seed.sha256,"section":{"start":0,"end":10}}]}
            ]
        });
        let mut wrong_dependency = plan.clone();
        wrong_dependency["tasks"][1]["dependencies"] = json!([]);
        assert_eq!(
            plan::validate(&wrong_dependency).unwrap_err().code(),
            "invalid_required_reports"
        );
        let mut wrong_digest = plan.clone();
        wrong_digest["tasks"][1]["required_reports"][1]["sha256"] = json!("0".repeat(64));
        assert_eq!(
            store
                .write(|db| plan::accept_tx(db, "t", "coord", "wrong", &wrong_digest))
                .unwrap_err()
                .code(),
            "required_report_unavailable"
        );
        store.write(|db| {
            plan::accept_tx(db, "t", "coord", "plan", &plan)?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
            db.execute("UPDATE runtime_nodes SET status='running',assignment_ref=node_id WHERE task_id='t'", [])?;
            Ok(())
        }).unwrap();
        let issue = |store: &Store, assignment: &str| {
            store
                .write(|db| {
                    let c = channels::issue_tx(
                        db,
                        "t",
                        &owner,
                        channels::Principal::Worker { assignment },
                    )?;
                    channels::bind_session_tx(db, &c, assignment)?;
                    let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                    Ok((c, i))
                })
                .unwrap()
        };
        let (producer, _) = issue(&store, "producer");
        let record = |store: &Store,
                      assignment: &str,
                      published: &cortex_core::store::documents::Published| {
            store.write(|db| {
            db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
                VALUES ('t','worker_result',?,?,?,'native-runtime','now')",
                (assignment,format!("record:{assignment}"),json!({"report_ref":published.report_id}).to_string()))?;
            let mut snapshot = completion::EvidenceSnapshot::default();
            snapshot.artifacts.insert(published.report_id.clone(), published.sha256.clone());
            completion::record_result_tx(db, "t", assignment,
                &json!({"report_ref":published.report_id,"summary":"Completed","checks":[]}), &snapshot)
        })
        };
        record(&store, "producer", &report).unwrap();
        drop(producer);
        let (section, section_identity) = issue(&store, "section");
        let (whole, whole_identity) = issue(&store, "whole");
        let selected = store
            .read(|db| {
                cortex_core::assignment_brief::extras(
                    db,
                    "t",
                    "section",
                    "worker-explorer",
                    "execution",
                )
            })
            .unwrap();
        assert_eq!(
            selected["required_reports"][0]["report_id"],
            report.report_id
        );
        assert_eq!(selected["required_reports"][0]["sha256"], report.sha256);
        let unread = |store: &Store, channel: &Credential, i: &Identity| {
            crate::native_results::outstanding(store, channel, i, &json!({"checks":[]})).unwrap()
        };
        let preflight = |channel: &Credential, i: &Identity| {
            crate::native_context_tools::capsule(&store, channel, i, &json!({}), true).unwrap()
                ["result_preflight"]["required_reports"]
                .as_array()
                .unwrap()
                .clone()
        };
        let read = |store: &Store, channel: &Credential, i: &Identity, args: Value| {
            execute(store, channel, i, "read_report", &args).unwrap()
        };
        assert_eq!(
            unread(&store, &section, &section_identity).unwrap().0,
            "required_reports_unread"
        );
        let batch_read = |channel: &Credential, i: &Identity, args: Value| {
            execute_read(&store, channel, i, "read_report", &args, true)
        };
        let optional_page = batch_read(
            &section,
            &section_identity,
            json!({"report_id":optional.report_id}),
        )
        .unwrap();
        assert!(
            optional_page["markdown"]
                .as_str()
                .unwrap()
                .contains("Optional evidence")
        );
        assert_eq!(
            batch_read(
                &section,
                &section_identity,
                json!({"report_id":report.report_id,"start":45,"limit":20}),
            )
            .unwrap_err()
            .code(),
            "required_report_direct_read"
        );
        // Reading only the end using a real positioned read is not a whole-report chain.
        assert!(
            read(
                &store,
                &whole,
                &whole_identity,
                json!({"report_id":report.report_id,"start":4000})
            )["next_cursor"]
                .is_null()
        );
        assert!(unread(&store, &whole, &whole_identity).is_some());
        let first = read(
            &store,
            &whole,
            &whole_identity,
            json!({"report_id":report.report_id,"limit":2000}),
        );
        let total = first["total_characters"].as_u64().unwrap();
        assert_eq!(first["start_character"], 0);
        assert_eq!(first["end_character"], 2000);
        assert_eq!(first["remaining_characters"], total - 2000);
        assert!(first["next_cursor"].is_string());
        assert_eq!(
            batch_read(
                &whole,
                &whole_identity,
                json!({"cursor":first["next_cursor"],"limit":2000}),
            )
            .unwrap_err()
            .code(),
            "required_report_direct_read"
        );
        // A positioned page can return the same cursor as a later linked page.
        // Following it records the tail, but neither page connects to the start.
        let positioned = read(
            &store,
            &whole,
            &whole_identity,
            json!({"report_id":report.report_id,"start":3000,"limit":1000}),
        );
        let tail = read(
            &store,
            &whole,
            &whole_identity,
            json!({"cursor":positioned["next_cursor"],"limit":2000}),
        );
        assert_eq!(tail["start_character"], 4000);
        assert_eq!(tail["end_character"], total);
        assert!(tail["next_cursor"].is_null());
        let (_, mixed) = unread(&store, &whole, &whole_identity).unwrap();
        assert!(
            mixed
                .iter()
                .any(|item| item.contains("whole report: cursor continuation"))
        );
        assert!(
            mixed
                .iter()
                .any(|item| item.contains("unread characters 0..10"))
        );
        let missing = preflight(&whole, &whole_identity);
        assert_eq!(missing[0]["next_cursor"], first["next_cursor"]);
        assert_eq!(
            missing[0]["missing_characters"],
            json!([{"start":2000,"end":total}])
        );
        assert_eq!(
            missing[1]["missing_characters"],
            json!([{"start":0,"end":10}])
        );
        read(
            &store,
            &whole,
            &whole_identity,
            json!({"report_id":seed.report_id,"start":0,"limit":10}),
        );
        let whole_submission = json!({"request_key":"whole-result","summary":"Read the source","checks":[],"objective_status":"complete","report":"## Evidence examined\n\nRead.\n\n## Findings\n\nDone.\n\n## Gaps and next steps\n\nNone."});
        let submit_whole = || {
            crate::native_results::submit(
                &store,
                &whole,
                &whole_identity,
                &whole_submission,
                completion::EvidenceSnapshot::default(),
                &[],
            )
        };
        // The read tools tell what remains before the submission, and a check_only
        // call names the same refusal the real submission gives, recording nothing.
        let progress = crate::native_required_progress::compute(&store, &whole, &whole_identity)
            .unwrap()
            .unwrap();
        assert_eq!(progress["required_reports"]["required"], 2, "{progress}");
        assert_eq!(progress["required_reports"]["unread"], 1, "{progress}");
        assert_eq!(
            progress["required_reports"]["next"][0]["report_id"],
            report.report_id
        );
        let mut reply = json!({"content":[{"type":"text","text":"{\"report_id\":\"x\"}"}],
            "structuredContent":{"report_id":"x"},"isError":false});
        crate::native_required_progress::attach(&mut reply, progress.clone());
        assert_eq!(reply["structuredContent"]["required_progress"], progress);
        let refusals = |store: &Store| -> i64 {
            store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE type='WORKER_RESULT_REFUSED'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap()
        };
        let before = refusals(&store);
        let checked = crate::native_results::check_only(
            &store,
            &whole,
            &whole_identity,
            &whole_submission,
            completion::EvidenceSnapshot::default(),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(checked["would_accept"], false, "{checked}");
        assert_eq!(checked["code"], "required_reports_unread");
        assert!(checked["missing"].to_string().contains(&report.report_id));
        assert_eq!(refusals(&store), before);
        assert_eq!(
            submit_whole().unwrap_err().code(),
            "required_reports_unread"
        );
        let (code, missing) = unread(&store, &whole, &whole_identity).unwrap();
        assert_eq!(code, "required_reports_unread");
        assert_eq!(
            missing,
            [format!(
                "{} (whole report: cursor continuation required from character 2000; resume with next_cursor from the last linked page, or restart at character 0 and follow each next_cursor)",
                report.report_id
            )]
        );

        // Add the missing link after the tail receipt, then reread every page
        // in order. The identical tail receipt is still earlier than this link.
        let link = read(
            &store,
            &whole,
            &whole_identity,
            json!({"cursor":first["next_cursor"],"limit":2000}),
        );
        assert_eq!(link["start_character"], 2000);
        assert_eq!(link["end_character"], 4000);
        assert_eq!(link["remaining_characters"], total - 4000);
        assert!(link["next_cursor"] == positioned["next_cursor"]);
        let first = read(
            &store,
            &whole,
            &whole_identity,
            json!({"report_id":report.report_id,"limit":2000}),
        );
        let second = read(
            &store,
            &whole,
            &whole_identity,
            json!({"cursor":first["next_cursor"],"limit":2000}),
        );
        assert!(link["next_cursor"] == second["next_cursor"]);
        let last = read(
            &store,
            &whole,
            &whole_identity,
            json!({"cursor":second["next_cursor"],"limit":2000}),
        );
        assert_eq!(last["start_character"], 4000);
        assert_eq!(last["end_character"], total);
        assert_eq!(last["remaining_characters"], 0);
        assert!(last["next_cursor"].is_null());
        store
            .read(|db| {
                let observation = |start| {
                    db.query_row(
                        "SELECT count(*), min(id) FROM runtime_events
                         WHERE task_id='t' AND type='REPORT_PAGE_READ' AND actor='runtime'
                           AND json_extract(payload_json,'$.channel_id')=?1
                           AND json_extract(payload_json,'$.report_id')=?2
                           AND json_extract(payload_json,'$.start_character')=?3
                           AND json_type(payload_json,'$.cursor')='text'",
                        (&whole.channel_id, &report.report_id, start),
                        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                    )
                };
                let (tail_count, tail_id) = observation(4000)?;
                let (link_count, link_id) = observation(2000)?;
                assert_eq!((tail_count, link_count), (1, 1));
                assert!(tail_id < link_id);

                use cortex_core::required_reports::{for_assignment, read_coverage};
                let mut selected = for_assignment(db, "t", "whole")?.remove(0);
                assert_eq!(selected["report_id"], report.report_id);
                let covered = |assignment: &str, channel: &str, attempt: &str, selected: &Value| {
                    read_coverage(db, "t", assignment, channel, attempt, selected, Some(total))
                        .map(|coverage| coverage.complete)
                };
                let channel = whole.channel_id.as_str();
                let attempt = whole_identity.attempt.as_str();
                assert!(!covered("section", channel, attempt, &selected)?);
                assert!(!covered("whole", &section.channel_id, attempt, &selected)?);
                assert!(!covered(
                    "whole",
                    channel,
                    &section_identity.attempt,
                    &selected
                )?);
                let mut rebound = selected.clone();
                rebound["binding_event"] = json!(db.query_row(
                    "SELECT max(id) FROM runtime_events WHERE task_id='t'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?);
                assert!(!covered("whole", channel, attempt, &rebound)?);
                selected["sha256"] = json!(seed.sha256);
                assert!(!covered("whole", channel, attempt, &selected)?);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            submit_whole()
                .map(|value| value["outcome"].clone())
                .map_err(|error| error.code()),
            Ok(json!("recorded")),
            "a sequential reread must use the earlier, deduplicated tail receipt"
        );
        assert!(preflight(&whole, &whole_identity).is_empty());
        assert!(unread(&store, &section, &section_identity).is_some());

        read(
            &store,
            &section,
            &section_identity,
            json!({"report_id":seed.report_id}),
        );
        read(
            &store,
            &section,
            &section_identity,
            json!({"report_id":report.report_id,"start":60,"limit":5}),
        );
        read(
            &store,
            &section,
            &section_identity,
            json!({"report_id":report.report_id,"start":60,"limit":5}),
        );
        let (_, missing) = unread(&store, &section, &section_identity).unwrap();
        assert_eq!(
            missing,
            [format!("{} (unread characters 45..60)", report.report_id)]
        );
        let first = read(
            &store,
            &section,
            &section_identity,
            json!({"report_id":report.report_id,"start":45,"limit":10}),
        );
        assert_eq!(first["markdown"].as_str().unwrap().chars().count(), 10);
        read(
            &store,
            &section,
            &section_identity,
            json!({"cursor":first["next_cursor"],"limit":10}),
        );
        assert!(unread(&store, &section, &section_identity).is_none());
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        assert!(unread(&store, &section, &section_identity).is_none());
        let filename = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT filename FROM reports WHERE id=?",
                    [&seed.report_id],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap();
        let path = store.key().directory().join("t").join(filename);
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"changed").unwrap();
        assert!(unread(&store, &section, &section_identity).is_some());
        std::fs::write(&path, original).unwrap();
        // Dispatch delivers the required reads up front on a fresh attempt: nothing is
        // left unread there, without any refusal round.
        store.write(|db| {
            channels::revoke_tx(db, &section.channel_id)?;
            db.execute("UPDATE runtime_nodes SET assignment_ref='dispatched' WHERE task_id='t' AND node_id='section'", [])?;
            Ok(())
        }).unwrap();
        let (dispatched, dispatched_identity) = issue(&store, "dispatched");
        assert!(unread(&store, &dispatched, &dispatched_identity).is_some());
        let at_dispatch =
            crate::native_review_delivery::at_dispatch(&store, &dispatched, &dispatched_identity)
                .expect("required reports are delivered at dispatch");
        assert_eq!(at_dispatch["delivered_as_read"], true);
        assert!(unread(&store, &dispatched, &dispatched_identity).is_none());
        store.write(|db| {
            channels::revoke_tx(db, &dispatched.channel_id)?;
            db.execute("UPDATE runtime_nodes SET assignment_ref='replacement' WHERE task_id='t' AND node_id='section'", [])?;
            Ok(())
        }).unwrap();
        let (replacement, replacement_identity) = issue(&store, "replacement");
        assert!(unread(&store, &replacement, &replacement_identity).is_some());
        let submission = json!({
            "request_key":"selected-material","summary":"Used the exact selected source","checks":[],
            "objective_status":"complete",
            "report":"## Evidence examined\n\nRead the selected source.\n\n## Findings\n\nUsed the evidence.\n\n## Gaps and next steps\n\nNone."
        });
        validate(&replacement_identity, "result_submit", &submission).unwrap();
        let submit = || {
            crate::native_results::submit(
                &store,
                &replacement,
                &replacement_identity,
                &submission,
                completion::EvidenceSnapshot::default(),
                &[],
            )
        };
        assert_eq!(submit().unwrap_err().code(), "required_reports_unread");
        let published_count = || {
            store
                .read(|db| {
                    Ok(
                        db.query_row("SELECT count(*) FROM reports WHERE task_id='t'", [], |r| {
                            r.get::<_, i64>(0)
                        })?,
                    )
                })
                .unwrap()
        };
        // The pipeline plus the seed, required and optional fixture reports.
        assert_eq!(published_count(), 4);
        // The refusal delivers the unread required pages as recorded reads: the
        // same result is accepted in the next round, and an unavailable report is
        // never delivered.
        let (code, missing) = unread(&store, &replacement, &replacement_identity).unwrap();
        assert_eq!(code, "required_reports_unread");
        if repeat {
            // An unreadable edition never qualifies as a repeated coverage gap.
            let original = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"changed").unwrap();
            for _ in 0..2 {
                assert_eq!(submit().unwrap_err().code(), code);
                let (_, unavailable) = unread(&store, &replacement, &replacement_identity).unwrap();
                crate::native_results::record_refusal(
                    &store,
                    &replacement,
                    &replacement_identity,
                    code,
                    Some(&unavailable),
                    &[],
                )
                .unwrap();
                assert_eq!(published_count(), 4);
                store.read(|db| {
                    let bound: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id='t' AND request_key='selected-material')", [], |r| r.get(0))?;
                    assert!(!bound);
                    Ok(())
                }).unwrap();
            }
            std::fs::write(&path, original).unwrap();
            assert_eq!(submit().unwrap_err().code(), code);
            crate::native_results::record_refusal(
                &store,
                &replacement,
                &replacement_identity,
                code,
                Some(&missing),
                &[],
            )
            .unwrap();
            assert_eq!(submit().unwrap()["outcome"], "recorded");
            assert_eq!(published_count(), 5);
            store.read(|db| {
                let raw: String = db.query_row("SELECT result_json FROM runtime_nodes WHERE task_id='t' AND assignment_ref='replacement'", [], |r| r.get(0))?;
                let result: Value = serde_json::from_str(&raw)?;
                assert_eq!(result["required_reports_waived"], true);
                assert!(result["checks"].as_array().unwrap().iter().any(|check|
                    check["outcome"] == "unverified" && check["source"] == "runtime"
                    && check["blocker"].as_str().is_some_and(|text| text.contains(&report.report_id))));
                Ok(())
            }).unwrap();
            drop(store);
            std::fs::remove_dir_all(tmp).unwrap();
            return;
        }
        let delivery = crate::native_review_delivery::inline(
            &store,
            &replacement,
            &replacement_identity,
            store.key().checkout_root(),
            false,
            code,
            &missing,
        )
        .expect("required reports are delivered inline");
        assert_eq!(delivery["delivered_as_read"], true);
        // A whole report arrives as a runtime digest (its receipt counts as the
        // read); the planner-specified section arrives as its pages.
        let digests: Vec<&str> = delivery["digests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["report_id"].as_str())
            .collect();
        let pages: Vec<&str> = delivery["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["report_id"].as_str())
            .collect();
        assert!(digests.contains(&seed.report_id.as_str()));
        assert!(pages.contains(&report.report_id.as_str()));
        assert!(!pages.contains(&seed.report_id.as_str()));
        for digest in delivery["digests"].as_array().unwrap() {
            assert!(digest.to_string().chars().count() <= 1_500);
        }
        assert!(unread(&store, &replacement, &replacement_identity).is_none());
        assert!(
            crate::native_review_delivery::inline(
                &store,
                &replacement,
                &replacement_identity,
                store.key().checkout_root(),
                false,
                "open_failed_check",
                &missing,
            )
            .is_none()
        );
        assert_eq!(submit().unwrap()["outcome"], "recorded");
        assert_eq!(published_count(), 5);
        drop(store);
        std::fs::remove_dir_all(tmp).unwrap();
    }
}

#[cfg(test)]
#[path = "../tests/support/typed_repair_publication.rs"]
mod typed_repair_publication;

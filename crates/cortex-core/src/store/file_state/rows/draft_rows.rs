//! Row images for materializing an acknowledged Workspace draft.
use super::{Cell, Record, TableRows};
use crate::{error::refuse, CoreError, CoreResult};
use serde_json::{json, Value};

const INVALID: CoreError = CoreError::Refused("invalid_workspace_request");

pub(in crate::store::file_state) struct DraftRowIds {
    pub task_sequence: i64,
    pub options: i64,
    pub options_hot: i64,
    pub request: i64,
}

fn table(name: &str, columns: &[&str], row: Record) -> TableRows {
    TableRows {
        name: name.into(),
        columns: columns.iter().map(|name| (*name).into()).collect(),
        touched: vec![vec![row[0].clone()]],
        rows: vec![row],
    }
}

/// Synthesize the domain rows from the same fields as the SQL draft write.
/// The caller allocates row identities and commits these rows together with
/// the outbox and sequence changes.
pub(in crate::store::file_state) fn draft_rows(
    command: &Value,
    receipt: &Value,
    project_row: &[Cell],
    checkout: &str,
    task: &str,
    digest: &str,
    ids: DraftRowIds,
) -> CoreResult<Vec<TableRows>> {
    let [project_rowid @ Cell::Integer(_), Cell::Text(project), Cell::Text(project_root), Cell::Text(actor), activated_at @ Cell::Text(_), Cell::Integer(project_version)] =
        project_row
    else {
        return refuse("unsupported_storage");
    };
    let payload = &command["payload"];
    if !task
        .strip_prefix("wt_")
        .is_some_and(|id| id.len() == 32 && uuid::Uuid::parse_str(id).is_ok())
        || payload.get("projectReleaseQualification").is_some()
        || payload.get("releaseQualification").is_some()
    {
        return Err(INVALID);
    }
    workspace_protocol::validate("Command", command).map_err(|_| INVALID)?;
    if command["protocol"]["major"] != 1
        || command["operation"] != "tasks.create"
        || command["projectId"] != project.as_str()
        || command["actorId"] != actor.as_str()
        || project_root != checkout
    {
        return refuse("unauthorized");
    }
    let minor = command["protocol"]["minor"].as_u64().unwrap_or_default();
    if payload["checkout"].get("existingBranch").is_some() && minor < 21 {
        return Err(INVALID);
    }
    if let Some(files) = payload.get("attachments") {
        crate::input::capture_from_wire(files)?;
    }
    let description = payload["description"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or(CoreError::Refused("description_required"))?;
    let title = payload["draftTitle"].as_str().map(str::trim);
    if title.is_some_and(str::is_empty) || title.is_some() && minor < 17 {
        return Err(INVALID);
    }
    let request = command["requestId"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    let recorded_at = receipt["recordedAt"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_owner_command"))?;
    chrono::DateTime::parse_from_rfc3339(recorded_at)
        .map_err(|_| CoreError::Refused("invalid_draft_time"))?;
    if command["target"] != project.as_str()
        || !command["ownerEpoch"].is_null()
        || *receipt
            != json!({
                "requestId": request,
                "outcome": "recorded",
                "target": task,
                "entityVersion": "1",
                "recordedAt": recorded_at,
            })
    {
        return refuse("owner_command_receipt_mismatch");
    }

    let mut options = payload.as_object().cloned().ok_or(INVALID)?;
    options.remove("description");
    if let Some(title) = title {
        options.insert("draftTitle".into(), json!(title));
    }
    let full_options = serde_json::to_string(&options)?;
    options.remove("attachments");
    let hot_options = serde_json::to_string(&options)?;
    let project_version = project_version
        .checked_add(1)
        .ok_or(CoreError::Refused("unsupported_storage"))?;
    let text = |s: &str| Cell::Text(s.to_owned());
    Ok(vec![
        table(
            "workspace_projects",
            &[
                "rowid",
                "project_id",
                "project_root",
                "activated_by",
                "activated_at",
                "version",
            ],
            vec![
                project_rowid.clone(),
                text(project),
                text(project_root),
                text(actor),
                activated_at.clone(),
                Cell::Integer(project_version),
            ],
        ),
        table(
            "workspace_requests",
            &[
                "rowid",
                "project_id",
                "actor_id",
                "request_id",
                "operation",
                "digest",
                "receipt_json",
            ],
            vec![
                Cell::Integer(ids.request),
                text(project),
                text(actor),
                text(request),
                text("tasks.create"),
                text(digest),
                Cell::Text(serde_json::to_string(receipt)?),
            ],
        ),
        table(
            "workspace_task_options",
            &["rowid", "task_id", "options_json"],
            vec![
                Cell::Integer(ids.options),
                text(task),
                Cell::Text(full_options),
            ],
        ),
        table(
            "workspace_task_options_hot",
            &["rowid", "task_id", "options_json"],
            vec![
                Cell::Integer(ids.options_hot),
                text(task),
                Cell::Text(hot_options),
            ],
        ),
        table(
            "workspace_tasks",
            &[
                "sequence",
                "task_id",
                "project_id",
                "description",
                "version",
                "execution_id",
                "created_at",
            ],
            vec![
                Cell::Integer(ids.task_sequence),
                text(task),
                text(project),
                text(description),
                Cell::Integer(1),
                Cell::Null,
                text(recorded_at),
            ],
        ),
    ]
    .into_iter()
    .map(TableRows::canonical)
    .collect())
}

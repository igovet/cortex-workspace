use crate::model::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use workspace_protocol::read::{BoardSnapshotReply, QueryReply};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskCardFacts {
    pub status: Option<TaskStatus>,
    pub conflict: Option<String>,
    pub issue: Option<String>,
    pub closed_as: Option<String>,
    pub workspace_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanningFacts {
    pub question_count: usize,
    pub last_question: Option<String>,
    pub failure_text: Option<String>,
    pub failure_at: Option<i64>,
    pub owner_stopped: bool,
    pub deletion_pending: bool,
}

pub(crate) struct BoardRows {
    pub tasks: Vec<Task>,
    pub sprints: Vec<Sprint>,
    pub archived: HashSet<TaskId>,
    pub acceptances: HashMap<TaskId, Acceptance>,
    pub cards: HashMap<TaskId, TaskCardFacts>,
    pub planning: HashMap<SprintId, PlanningFacts>,
    pub has_git: Option<bool>,
}

pub(crate) fn board_rows(
    project: &Project,
    reply: BoardSnapshotReply,
) -> Result<BoardRows, &'static str> {
    let QueryReply::Board(page) = reply.projection.data else {
        return Err("invalid_board_snapshot");
    };
    let product = &reply.board_product;
    if !product["tasks"].is_object()
        || page.next_cursor.is_some()
        || page.high_watermark != reply.projection.high_watermark
    {
        return Err("invalid_board_snapshot");
    }
    let raw_ids: HashSet<_> = page.items.iter().map(|row| row.task_id.as_str()).collect();
    if raw_ids.len() != page.items.len() {
        return Err("duplicate_row");
    }
    let mut archived = HashSet::new();
    let mut cards = HashMap::new();
    let mut planning = HashMap::new();
    let mut deleted_members = HashSet::new();
    let mut acceptances = HashMap::new();
    let mut sprints = Vec::new();
    let mut membership = HashMap::new();
    for saved in product["sprints"].as_array().ok_or("invalid_sprints")? {
        let mut sprint = sprint_record(project, saved.clone())?;
        let deleted: HashSet<_> = saved["deletedTaskIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        sprint.task_ids.retain(|task| {
            let removed = deleted.contains(task.as_str())
                || product["tasks"][task.as_str()]["purged"].as_bool() == Some(true);
            if removed {
                deleted_members.insert(task.clone());
            }
            !removed
        });
        if sprint
            .task_ids
            .iter()
            .any(|id| !raw_ids.contains(id.as_str()))
        {
            return Err("unread_sprint_members");
        }
        let failure = &saved["planningFailure"];
        let questions = sprint
            .conversation
            .iter()
            .flatten()
            .filter(|entry| entry.kind == SprintEntryKind::Question);
        planning.insert(
            sprint.id.clone(),
            PlanningFacts {
                question_count: questions.clone().count(),
                last_question: questions.last().map(|question| question.text.clone()),
                failure_text: string(failure).or_else(|| string(&failure["text"])),
                failure_at: failure["at"].as_i64(),
                owner_stopped: failure["kind"] == "owner_stopped",
                deletion_pending: saved["deleting"] == true,
            },
        );
        for task in &sprint.task_ids {
            if membership.insert(task.clone(), sprint.id.clone()).is_some() {
                return Err("duplicate_sprint_member");
            }
        }
        sprints.push(sprint);
    }
    let mut tasks = Vec::new();
    for row in page.items {
        let saved = &product["tasks"][&row.task_id];
        if saved["purged"].as_bool() == Some(true)
            || deleted_members.contains(&TaskId::from(row.task_id.as_str()))
        {
            continue;
        }
        let mut task = task_record(project, row, saved);
        if !saved.is_null() {
            task.presentation =
                serde_json::from_value(saved.clone()).map_err(|_| "invalid_task_presentation")?;
        }
        cards.insert(
            task.id.clone(),
            TaskCardFacts {
                status: serde_json::from_value(saved["status"].clone()).ok(),
                conflict: string(&saved["conflict"]),
                issue: string(&saved["issue"])
                    .or_else(|| task.projection.as_ref()?.wait_reason.clone()),
                closed_as: string(&saved["closedAs"]),
                workspace_digest: string(&saved["workspaceDigest"]),
            },
        );
        if task.presentation.archive.is_some() {
            archived.insert(task.id.clone());
        }
        if let Ok(acceptance) = serde_json::from_value(saved["acceptance"].clone()) {
            if !matches!(
                task.status,
                Some(TaskStatus::Working | TaskStatus::ClosedUnverified)
            ) && !task
                .projection
                .as_ref()
                .is_some_and(|p| p.warnings.iter().any(|w| w == "owner_completed_externally"))
            {
                acceptances.insert(task.id.clone(), acceptance);
            }
        }
        task.sprint_id = membership.get(&task.id).cloned();
        tasks.push(task);
    }
    Ok(BoardRows {
        tasks,
        sprints,
        archived,
        acceptances,
        cards,
        planning,
        has_git: product["hasGit"].as_bool(),
    })
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn sprint_record(project: &Project, mut value: Value) -> Result<Sprint, &'static str> {
    let record = value.as_object_mut().ok_or("invalid_sprint")?;
    if record
        .get("projectId")
        .is_some_and(|id| id.as_str() != Some(project.id.as_str()))
    {
        return Err("foreign_sprint");
    }
    record.insert("projectId".into(), Value::String(project.id.to_string()));
    serde_json::from_value(value).map_err(|_| "invalid_sprint")
}

pub(crate) fn task_record(project: &Project, row: TaskProjection, saved: &Value) -> Task {
    let status = projection_status(&row);
    let warns = |warning: &str| row.warnings.iter().any(|w| w == warning);
    let durable_close = status == Some(TaskStatus::ClosedUnverified)
        || warns("owner_resolved_without_certification");
    let saved_status = serde_json::from_value::<TaskStatus>(saved["status"].clone()).ok();
    let reopened = matches!(
        status,
        Some(TaskStatus::Working | TaskStatus::NeedsYou | TaskStatus::Paused)
    ) && saved_status == Some(TaskStatus::ReadyToMerge);
    let description = match row.description_availability.as_deref() {
        Some(availability) if availability != "available" => None,
        _ if warns("description_unavailable:page_limit") => None,
        _ => Some(row.description.clone()),
    };
    Task {
        id: row.task_id.as_str().into(),
        project_id: project.id.clone(),
        sprint_id: None,
        planning_sprint_id: row.planning_sprint_id.as_deref().map(SprintId::from),
        execution_id: row.execution_id.as_deref().map(ExecutionId::from),
        title: saved["title"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| row.title.clone()),
        description,
        description_preview: row.description_preview.clone(),
        status: if durable_close || reopened || status.is_none() {
            status
        } else {
            saved_status.or(status)
        },
        source_version: Some(row.version),
        checkout: serde_json::from_value(saved["checkout"].clone())
            .ok()
            .or_else(|| {
                project.open_branch.as_ref().map(|branch| Checkout::Main {
                    branch: branch.clone(),
                })
            }),
        target_branch: saved["targetBranch"].as_str().map(str::to_owned),
        dependencies: serde_json::from_value(saved["dependencies"].clone()).ok(),
        settings: serde_json::from_value(saved["settings"].clone()).ok(),
        projection: Some(row),
        presentation: TaskPresentation::default(),
    }
}

pub(crate) fn task_overlay(
    task_id: TaskId,
    row: &Value,
    comments: &Value,
    recorded_edit_paths: Option<std::collections::BTreeSet<String>>,
) -> serde_json::Result<TaskOverlay> {
    let optional = |key: &str| row[key].clone();
    let result = &row["result"];
    Ok(TaskOverlay {
        task_id,
        execution_id: serde_json::from_value(optional("executionId"))?,
        checkout: serde_json::from_value(optional("checkout"))?,
        target_branch: serde_json::from_value(optional("targetBranch"))?,
        status: serde_json::from_value(optional("status"))?,
        result: if result["digest"].is_null() {
            None
        } else {
            serde_json::from_value(result.clone())?
        },
        pending_result: if result["digest"].is_null() {
            serde_json::from_value(result.clone())?
        } else {
            None
        },
        acceptance: serde_json::from_value(optional("acceptance"))?,
        review: serde_json::from_value(optional("reviewActions"))?,
        git: serde_json::from_value(optional("integrationFacts"))?,
        comments: serde_json::from_value(comments.clone())?,
        recorded_edit_paths,
        presentation: serde_json::from_value(row.clone())?,
    })
}

/// The service's repo.snapshot contains both the shallow status of the main
/// checkout and independent facts for Git, Code and task diffs.
pub(crate) fn repository_snapshot(
    project: &ProjectId,
    value: Value,
) -> Result<RepositorySnapshot, &'static str> {
    let has_git = value["hasGit"].as_bool().ok_or("invalid_repository")?;
    let details: ProjectRepository =
        serde_json::from_value(value).map_err(|_| "invalid_repository")?;
    let mut ids = HashSet::new();
    if &details.project_id != project
        || details
            .checkouts
            .iter()
            .any(|row| &row.project_id != project || !ids.insert(&row.id))
    {
        return Err("invalid_checkout_scope");
    }
    let mut mains = details
        .checkouts
        .iter()
        .filter(|row| row.kind == CheckoutKind::Main);
    let main = mains.next().ok_or("missing_main_checkout")?;
    if mains.next().is_some() {
        return Err("duplicate_main_checkout");
    }
    Ok(RepositorySnapshot {
        has_git,
        branch: (!details.open_branch.is_empty()).then(|| details.open_branch.clone()),
        // Empty branch alone is not evidence of detached HEAD.
        detached: None,
        dirty: has_git.then_some(!main.files.is_empty()),
        ahead: has_git.then_some(main.ahead),
        behind: has_git.then_some(main.behind),
        details: Some(details),
    })
}

/// Decode the complete decision snapshot carried by a history-follow frame.
/// Bind it to the frame's execution, watermark and history decision revision.
pub(crate) fn follow_decisions(
    value: Value,
    execution: &ExecutionId,
    through: Version,
    revision: Option<&str>,
) -> Result<Vec<Decision>, &'static str> {
    let page = decision_page(value, execution)?;
    if page.next_cursor.is_some()
        || page.through != through
        || Some(page.revision.as_str()) != revision
    {
        return Err("unbound_decision_page");
    }
    Ok(page.rows)
}

pub(crate) struct DecisionPageRows {
    pub revision: String,
    pub next_cursor: Option<String>,
    pub through: Version,
    pub rows: Vec<Decision>,
}

pub(crate) fn decision_page(
    value: Value,
    execution: &ExecutionId,
) -> Result<DecisionPageRows, &'static str> {
    let page =
        workspace_protocol::DecisionPage::try_from(value).map_err(|_| "invalid_decision_page")?;
    let page = page.as_value();
    let mut ids = HashSet::new();
    let rows = page["items"]
        .as_array()
        .ok_or("invalid_decision_items")?
        .iter()
        .map(|wire| {
            let id = wire["decisionId"].as_str().ok_or("invalid_decision_id")?;
            if !ids.insert(id) || wire["executionId"] != execution.as_str() {
                return Err("foreign_decision");
            }
            decision_record(id, wire)
        })
        .collect::<Result<_, _>>()?;
    Ok(DecisionPageRows {
        revision: string(&page["decisionRevision"]).ok_or("invalid_decision_revision")?,
        next_cursor: string(&page["nextCursor"]),
        through: serde_json::from_value(page["highWatermark"].clone())
            .map_err(|_| "invalid_decision_watermark")?,
        rows,
    })
}

fn decision_record(id: &str, wire: &Value) -> Result<Decision, &'static str> {
    let status = wire["status"].as_str();
    let pending = status == Some("pending");
    let can_answer = pending
        && wire["allowedOperations"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|op| op == "decisions.answer"));
    let text = string(&wire["prompt"]).ok_or("invalid_decision_prompt")?;
    let permission = &wire["permission"];
    if wire["kind"] == "permission" || (wire["kind"] == "unknown" && permission.is_object()) {
        return Ok(Decision::Permission(Permission {
            id: id.into(),
            text,
            operation: string(&permission["operation"]),
            paths: serde_json::from_value(permission["paths"].clone()).ok(),
            withdrawn: !can_answer,
        }));
    }
    let at = |key: &str| {
        chrono::DateTime::parse_from_rfc3339(wire[key].as_str()?)
            .ok()
            .map(|date| date.timestamp_millis())
    };
    let answer = (status == Some("answered")).then(|| QuestionAnswer {
        text: string(&wire["answerText"]).unwrap_or_else(|| "Answered".into()),
        at: at("answeredAt"),
        attachments: wire["answerAttachments"].as_array().and_then(|files| {
            let files: Vec<AttachmentReference> = files
                .iter()
                .filter_map(|file| serde_json::from_value(file.clone()).ok())
                .filter(|file: &AttachmentReference| {
                    file.sha256.len() == 64
                        && file
                            .sha256
                            .bytes()
                            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
                })
                .collect();
            (!files.is_empty()).then_some(files)
        }),
    });
    let options = wire["options"]
        .as_array()
        .ok_or("invalid_decision_options")?
        .iter()
        .map(|opt| {
            Ok::<_, &'static str>(QuestionOption {
                label: string(&opt["label"]).ok_or("invalid_option_label")?,
                sub: string(&opt["detail"]).filter(|s| !s.is_empty()),
                option_id: string(&opt["optionId"]),
                recommended: (opt["recommended"] == true).then_some(true),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Decision::Question(Question {
        id: id.into(),
        from: string(&wire["askedBy"]).unwrap_or_default(),
        worker_id: wire["scope"]
            .as_str()
            .filter(|s| *s != "task")
            .map(WorkerId::from),
        text,
        description: string(&wire["description"]).filter(|s| !s.is_empty()),
        options,
        answer,
        withdrawn: !pending && status != Some("answered"),
        suspended: Some(pending && !can_answer),
        at: at("createdAt"),
        held: None, // A held batch answer is device-local, not a confirmed service answer.
        options_only: (wire["optionsOnly"] == true).then_some(true),
        batch_id: string(&wire["batchId"]),
        topic: string(&wire["topic"]).filter(|s| !s.is_empty()),
        replaced_by: wire["replacedBy"].as_str().map(QuestionId::from),
    }))
}

pub(crate) fn projection_status(row: &TaskProjection) -> Option<TaskStatus> {
    let warns = |warning: &str| row.warnings.iter().any(|w| w == warning);
    if warns("contradictory_evidence") {
        return (row.execution_id.is_some() && warns("owner_closed_unconfirmed"))
            .then_some(TaskStatus::ClosedUnverified);
    }
    if row.runtime_state.as_deref() == Some("RECOVERING") {
        if row.phase == "paused"
            && row.execution_state == "paused"
            && row
                .automatic_continuation
                .as_ref()
                .is_some_and(|v| v["pause"].is_object())
        {
            return Some(TaskStatus::Paused);
        }
        if row.phase == "recovery" && row.execution_state == "recovering" {
            if row.wait_reason.as_deref() == Some("automatic_continuation_pending")
                || warns("waiting_for_files")
                || warns("waiting_for_sprint_turn")
            {
                return Some(TaskStatus::Working);
            }
            if row.execution_id.is_some()
                && !warns("cancelled_worker_stopping")
                && row
                    .wait_reason
                    .as_ref()
                    .is_some_and(|reason| !reason.trim().is_empty())
            {
                return Some(TaskStatus::NeedsYou);
            }
        }
        return None;
    }
    let expected = match row.runtime_state.as_deref() {
        None => row.phase.as_str(),
        Some("CREATED" | "PLANNING" | "PLAN_READY") => "planning",
        Some("EXECUTING") => "execution",
        Some("REVIEWING") => "review",
        Some("VERIFYING") => "verification",
        Some("RECONCILING" | "ANSWER_READY") => "finalizing",
        Some("WAITING_USER") => "waiting",
        Some("BLOCKED") => "blocked",
        Some("FAILED") => "failed",
        Some("CANCELLED") => "stopped",
        Some("COMPLETED") => "result",
        Some("PAUSED") => "paused",
        Some(_) => return None,
    };
    if expected != row.phase {
        return None;
    }
    Some(match expected {
        "not_started" => TaskStatus::Draft,
        "planning" | "execution" | "review" | "verification" | "finalizing" => TaskStatus::Working,
        "paused" => TaskStatus::Paused,
        "waiting" if warns("owner_question_authoring_pending") => TaskStatus::Working,
        "waiting" | "blocked" => TaskStatus::NeedsYou,
        "failed" => TaskStatus::Failed,
        "stopped" if warns("owner_resolved_without_certification") => TaskStatus::Done,
        "stopped" => TaskStatus::Cancelled,
        "result" => TaskStatus::Review,
        _ => return None,
    })
}

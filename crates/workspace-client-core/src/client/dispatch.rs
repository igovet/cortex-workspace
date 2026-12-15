//! Bind typed intents to the service routes the current shells use.
use super::{ClientError, ClientReply, ClientRequest};
use crate::model::{
    Capabilities, ConversationUpdate, DirectorySearch, ExecutionKey, FolderListing,
    LiveSprintGraph, MachineId, Project, ProjectFacts, ProjectKey, ProjectionUpdate, ReadIdentity,
    ReadScope, ReadState, ReportTitle, ScopedProjectFacts, StoreInput, TaskKey, TaskPlan, Worker,
    WorkerStatus,
};
use crate::store::{
    selectors::decision_identity,
    wire::{decision_page, repository_snapshot, task_overlay},
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::OnceCell;
use workspace_client::{policy, Bridge};
use workspace_protocol::{
    core::{identity, CoreCommand, CoreQuery, RequestEnvelope, Target},
    read::{BoardSnapshotReply, QueryReply, ReadReply},
    sidebar::Snapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientProfile {
    Desktop,
    Phone,
}

pub(crate) fn refused(code: &str, message: &str) -> ClientError {
    ClientError::Refused {
        code: code.into(),
        message: message.into(),
    }
}

pub(crate) fn policy_refused() -> ClientError {
    refused("bridge_request_refused", "bridge_request_refused")
}

pub(crate) fn valid_id(id: &str) -> bool {
    identity(id).is_ok() && !id.chars().any(char::is_control)
}

pub(crate) fn project_of(scope: &ReadScope) -> Option<&ProjectKey> {
    match scope {
        ReadScope::Machine(_) => None,
        ReadScope::Project(project) => Some(project),
        ReadScope::Task(task) => Some(&task.project),
        ReadScope::Execution(execution) => Some(&execution.task.project),
    }
}

pub(crate) fn machine_of(scope: &ReadScope) -> &MachineId {
    match scope {
        ReadScope::Machine(machine) => machine,
        _ => {
            &project_of(scope)
                .expect("project-scoped request")
                .machine_id
        }
    }
}

pub(crate) fn scope_valid(scope: &ReadScope) -> bool {
    valid_id(machine_of(scope).as_str())
        && project_of(scope).is_none_or(|p| valid_id(p.project_id.as_str()))
        && match scope {
            ReadScope::Machine(_) | ReadScope::Project(_) => true,
            ReadScope::Task(t) => valid_id(t.task_id.as_str()),
            ReadScope::Execution(e) => {
                valid_id(e.task.task_id.as_str()) && valid_id(e.execution_id.as_str())
            }
        }
}

pub(crate) fn request_scope(request: &ClientRequest) -> Option<ReadScope> {
    Some(match request {
        ClientRequest::Capabilities { machine }
        | ClientRequest::Projects { machine }
        | ClientRequest::MachineOverview { machine }
        | ClientRequest::MachineSettings { machine }
        | ClientRequest::SearchDirectories { machine, .. } => ReadScope::Machine(machine.clone()),
        ClientRequest::Board { project }
        | ClientRequest::RepositoryFacts { project }
        | ClientRequest::ProjectStatus { project }
        | ClientRequest::ListFolders { project, .. }
        | ClientRequest::SidebarRead { project }
        | ClientRequest::SidebarMarkSeen { project, .. }
        | ClientRequest::Command { project, .. } => ReadScope::Project(project.clone()),
        ClientRequest::ProjectFacts { scope }
        | ClientRequest::SettledProjectFacts { scope }
        | ClientRequest::Subscribe { scope } => scope.clone(),
        ClientRequest::ReportTitle { task, .. } => ReadScope::Task(task.clone()),
        ClientRequest::ReportPage(page) => ReadScope::Execution(page.execution.clone()),
        ClientRequest::LiveSprintGraph { sprint } => ReadScope::Project(sprint.project.clone()),
        ClientRequest::Query { project, request } => match &request.body {
            CoreQuery::TaskGet(t) | CoreQuery::TaskState(t) | CoreQuery::TaskDescription(t) => {
                ReadScope::Task(TaskKey {
                    project: project.clone(),
                    task_id: t.id.clone().into(),
                })
            }
            _ => ReadScope::Project(project.clone()),
        },
        ClientRequest::PlanFacts { execution, .. }
        | ClientRequest::FollowHistory { execution, .. }
        | ClientRequest::Decisions { execution, .. } => ReadScope::Execution(execution.clone()),
        ClientRequest::NextHistoryFrame { .. } => return None,
    })
}

pub(crate) fn is_mutation(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::Command { .. } | ClientRequest::SidebarMarkSeen { .. }
    )
}

pub(crate) fn classified(error: &str, mutation: bool) -> ClientError {
    if let Some(message) = error.strip_prefix("refused:") {
        let code = if message == "This is not available from a phone." {
            "remote_operation_refused"
        } else {
            message
                .strip_prefix("project_store:")
                .and_then(|value| value.split_once(':').map(|(code, _)| code))
                .unwrap_or("service_refused")
        };
        return refused(code, message);
    }
    match error {
        "bridge_request_refused" => policy_refused(),
        "project_folder_missing" => refused(error, error),
        "unknown_outcome" | "native_start_outcome_unknown" => ClientError::OutcomeUnknown,
        "service_disconnected"
        | "service_timeout"
        | "service_request_failed"
        | "service_invalid_response"
            if mutation =>
        {
            ClientError::OutcomeUnknown
        }
        "service_request_failed" | "service_invalid_response" => ClientError::InvalidMessage,
        "invalid_project" | "service_invalid_request" => policy_refused(),
        "service_disconnected" | "service_timeout" => ClientError::Disconnected,
        // Connector codes, no authenticated request bytes were sent.
        _ => ClientError::Unavailable {
            reason: error.into(),
        },
    }
}

pub(crate) async fn call(
    bridge: &Bridge,
    profile: ClientProfile,
    method: &str,
    message: Value,
    mutation: bool,
) -> Result<Value, ClientError> {
    let body = json!({"operation":method,"message":message});
    let call = match profile {
        // This is a trusted native caller, not an origin supplied by the UI.
        ClientProfile::Desktop => policy::authorize("main", "tauri://localhost/", body),
        ClientProfile::Phone => policy::authorize_phone(body),
    }
    .map_err(|error| classified(&error, false))?;
    bridge
        .request(call)
        .await
        .map_err(|error| classified(&error, mutation))
}

pub(crate) async fn capabilities(
    bridge: &Bridge,
    profile: ClientProfile,
) -> Result<Capabilities, ClientError> {
    let value = call(bridge, profile, "service.capabilities", json!({}), false).await?;
    let caps: Capabilities = decode(value)?;
    if caps.methods.iter().any(|method| !valid_id(method)) {
        return Err(ClientError::InvalidMessage);
    }
    Ok(caps)
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ClientError> {
    #[cfg(test)]
    if value["marks"][0]["row"] == "t:parser-thread" {
        if let Some(observer) = PARSER_THREAD.get() {
            let _ = observer.send(std::thread::current().id());
        }
    }
    serde_json::from_value(value).map_err(|_| ClientError::InvalidMessage)
}

#[cfg(test)]
static PARSER_THREAD: std::sync::OnceLock<std::sync::mpsc::Sender<std::thread::ThreadId>> =
    std::sync::OnceLock::new();

pub(crate) fn store(input: StoreInput) -> ClientReply {
    ClientReply::Store(Box::new(input))
}

fn projection(read: &ReadIdentity, update: ProjectionUpdate) -> ClientReply {
    store(StoreInput::Projection {
        read: read.clone(),
        update: Box::new(update),
    })
}

fn bind_native(
    read: &mut ReadIdentity,
    reply: &ReadReply,
    project: &ProjectKey,
) -> Result<(), ClientError> {
    let valid = reply.project_id == project.project_id.as_str() && valid_id(&reply.generation);
    if !valid {
        return Err(ClientError::InvalidMessage);
    }
    read.service_generation = Some(reply.generation.clone());
    read.version = Some(reply.version);
    read.high_watermark = Some(reply.high_watermark);
    Ok(())
}

pub(crate) async fn ordinary(
    bridge: &Bridge,
    profile: ClientProfile,
    caps: &OnceCell<Capabilities>,
    request: ClientRequest,
    read: &mut ReadIdentity,
) -> Result<ClientReply, ClientError> {
    match request {
        ClientRequest::Capabilities { .. } => {
            let caps = caps
                .get_or_try_init(|| capabilities(bridge, profile))
                .await?;
            Ok(ClientReply::Capabilities(caps.clone()))
        }
        ClientRequest::Projects { machine } => {
            let raw = call(bridge, profile, "projects.list", json!({}), false).await?;
            let mut ids = std::collections::BTreeSet::new();
            raw.as_array()
                .ok_or(ClientError::InvalidMessage)?
                .iter()
                .map(|row| {
                    let id = row["projectId"]
                        .as_str()
                        .filter(|id| valid_id(id))
                        .ok_or(ClientError::InvalidMessage)?;
                    if !ids.insert(id) || row.get("activation").is_none() {
                        return Err(ClientError::InvalidMessage);
                    }
                    Ok(Project {
                        id: id.into(),
                        machine_id: machine.clone(),
                        name: row["displayName"]
                            .as_str()
                            .ok_or(ClientError::InvalidMessage)?
                            .into(),
                        repository: row["canonicalRoot"]
                            .as_str()
                            .ok_or(ClientError::InvalidMessage)?
                            .into(),
                        open_branch: None,
                        default_branch: None,
                        activated: Some(!row["activation"].is_null()),
                        issue: None,
                        issue_cause: None,
                    })
                })
                .collect::<Result<Vec<_>, _>>()
                .map(ClientReply::Projects)
        }
        ClientRequest::ProjectStatus { project } => {
            let raw = call(
                bridge,
                profile,
                "projects.status",
                json!({"projectId":project.project_id}),
                false,
            )
            .await?;
            Ok(ClientReply::ProjectStatus(decode(raw)?))
        }
        ClientRequest::Board { project } => {
            let caps = caps
                .get_or_try_init(|| capabilities(bridge, profile))
                .await?;
            let request = RequestEnvelope {
                protocol: Default::default(),
                request_id: format!("client-board-{}", read.order),
                project_id: Some(project.project_id.to_string()),
                expected_version: None,
                expected_owner_epoch: None,
                body: CoreQuery::TasksBoard(Target {
                    id: project.project_id.to_string(),
                }),
            };
            if !caps.methods.contains("native.board.snapshot") {
                if !caps.methods.contains("native.board") {
                    return Err(unsupported());
                }
                return native_query(bridge, profile, &project, request, read).await;
            }
            let value = call(
                bridge,
                profile,
                "native.board.snapshot",
                encode(request)?,
                false,
            )
            .await?;
            let board: BoardSnapshotReply = decode(value)?;
            // The typed projection and the saved membership must name the same project.
            validate_product(&board.board_product, &project)?;
            bind_native(read, &board.projection, &project)?;
            Ok(projection(read, ProjectionUpdate::Board(board)))
        }
        ClientRequest::Query { project, request } => {
            native_query(bridge, profile, &project, request, read).await
        }
        ClientRequest::SidebarRead { project } => {
            sidebar(
                bridge,
                profile,
                "sidebar.read",
                json!({"projectId":project.project_id}),
                read,
                false,
            )
            .await
        }
        ClientRequest::SidebarMarkSeen {
            project,
            baseline,
            marks,
        } => {
            sidebar(
                bridge,
                profile,
                "sidebar.markSeen",
                json!({"projectId":project.project_id,"baseline":baseline,"marks":marks}),
                read,
                true,
            )
            .await
        }
        ClientRequest::ProjectFacts { scope } => {
            project_facts(bridge, profile, scope, read, true).await
        }
        ClientRequest::SettledProjectFacts { scope } => {
            project_facts(bridge, profile, scope, read, false).await
        }
        ClientRequest::PlanFacts {
            execution, cursor, ..
        } => {
            let mut params = json!({"taskId":execution.task.task_id,"planDetail":true});
            if let Some(cursor) = cursor {
                params["historyCursor"] = json!(cursor);
            }
            let raw = helper(bridge, profile, &execution.task.project, "workers", params).await?;
            // Bind each continuation to the last displayed event and reject
            // duplicate, reversed or missing rows before they reach the reader.
            let mut last = cursor;
            let history = raw["history"].as_array();
            if cursor.is_some() && history.is_none_or(Vec::is_empty) {
                return Err(ClientError::InvalidMessage);
            }
            for change in history.into_iter().flatten() {
                let id = change["id"].as_u64().ok_or(ClientError::InvalidMessage)?;
                if id == 0 || last.is_some_and(|previous| id >= previous) {
                    return Err(ClientError::InvalidMessage);
                }
                last = Some(id);
            }
            let more = raw["historyMore"] == true;
            let page: TaskPlan = decode(raw)?;
            let mut ids = std::collections::HashSet::new();
            if page.nodes.is_empty()
                || page
                    .nodes
                    .iter()
                    .any(|step| step.id.is_empty() || !ids.insert(&step.id))
                || more != page.history_cursor.is_some()
                || more && page.history_cursor != last
            {
                return Err(ClientError::InvalidMessage);
            }
            Ok(ClientReply::PlanPage(page))
        }
        ClientRequest::RepositoryFacts { project } => {
            repository_facts(bridge, profile, &project).await
        }
        ClientRequest::Decisions {
            execution,
            expected_revision,
        } => {
            execution_decisions(
                bridge,
                profile,
                read,
                &execution,
                expected_revision.as_deref(),
            )
            .await
        }
        ClientRequest::MachineOverview { .. } => {
            let value = read_helper(bridge, profile, None, "overview", json!({})).await?;
            Ok(ClientReply::MachineOverview(decode(value)?))
        }
        ClientRequest::MachineSettings { .. } => {
            let value = read_helper(bridge, profile, None, "config.read", json!({})).await?;
            if !value["config"].is_object() {
                return Err(ClientError::InvalidMessage);
            }
            Ok(ClientReply::MachineSettings(value))
        }
        ClientRequest::SearchDirectories {
            session,
            query,
            limit,
            ..
        } => {
            let mut params = json!({"session":session,"query":query});
            if let Some(limit) = limit {
                params["limit"] = json!(limit);
            }
            let search: DirectorySearch =
                decode(call(bridge, profile, "directories.search", params, false).await?)?;
            if search.query != query {
                return Err(ClientError::InvalidMessage);
            }
            Ok(ClientReply::DirectorySearch(search))
        }
        ClientRequest::ListFolders {
            project,
            checkout_id,
            dirs,
            overview,
        } => {
            let value = helper(
                bridge,
                profile,
                &project,
                "repo.list",
                json!({"checkoutId":checkout_id,"dirs":dirs,"overview":overview}),
            )
            .await?;
            let listing: FolderListing = decode(value)?;
            if listing.folders.len() != dirs.len()
                || listing
                    .folders
                    .iter()
                    .zip(&dirs)
                    .any(|(folder, dir)| folder.path() != dir)
                || listing.overview.is_some() != overview
            {
                return Err(ClientError::InvalidMessage);
            }
            Ok(ClientReply::FolderListing(listing))
        }
        ClientRequest::ReportPage(request) => {
            let raw = call(bridge, profile, "reports.read", json!({
                "protocol":{"major":workspace_protocol::WIRE_MAJOR,"minor":workspace_protocol::WIRE_MINOR},
                "requestId":format!("report-{}", read.order),
                "projectId":request.execution.task.project.project_id,"operation":"reports.read",
                "target":request.report_id,"cursor":request.cursor,"limit":4000
            }), false).await?;
            let page: workspace_protocol::ReportPage = decode(raw)?;
            let value = page.as_value();
            let content = value["markdown"]
                .as_str()
                .ok_or(ClientError::InvalidMessage)?;
            let next_cursor = value["nextCursor"].as_str();
            if value["reportId"] != request.report_id
                || value["partial"] != next_cursor.is_some()
                || next_cursor.is_some_and(|next| {
                    content.is_empty() || Some(next) == request.cursor.as_deref()
                })
            {
                return Err(ClientError::InvalidMessage);
            }
            Ok(ClientReply::ReportPage(super::ReportContent {
                title: value["title"]
                    .as_str()
                    .ok_or(ClientError::InvalidMessage)?
                    .into(),
                content: content.into(),
                next_cursor: next_cursor.map(str::to_owned),
            }))
        }
        ClientRequest::ReportTitle { task, report_id } => {
            let raw = call(bridge, profile, "reports.read", json!({
                "protocol":{"major":workspace_protocol::WIRE_MAJOR,"minor":workspace_protocol::WIRE_MINOR},
                "requestId":format!("title-{}", read.order),
                "projectId":task.project.project_id,"operation":"reports.read",
                "target":report_id,"limit":1
            }), false).await?;
            let page: workspace_protocol::ReportPage = decode(raw)?;
            let value = page.as_value();
            if value["reportId"] != report_id {
                return Err(ClientError::InvalidMessage);
            }
            let title = value["title"].as_str().ok_or(ClientError::InvalidMessage)?;
            Ok(ClientReply::ReportTitle(ReportTitle {
                report_id,
                title: title.into(),
            }))
        }
        ClientRequest::LiveSprintGraph { sprint } => {
            if profile == ClientProfile::Phone {
                // The host's independent remote allowlist excludes this action.
                return Err(refused(
                    "remote_operation_refused",
                    "This is not available from a phone.",
                ));
            }
            if !valid_id(sprint.sprint_id.as_str()) {
                return Err(policy_refused());
            }
            let graph: LiveSprintGraph = decode(
                helper(
                    bridge,
                    profile,
                    &sprint.project,
                    "product.sprint",
                    json!({"action":"live_graph","sprintId":sprint.sprint_id}),
                )
                .await?,
            )?;
            if graph.contract_version != 1
                || graph.sprint_id != sprint.sprint_id
                || graph.graph_revision.is_empty()
            {
                return Err(ClientError::InvalidMessage);
            }
            Ok(projection(read, ProjectionUpdate::LiveSprintGraph(graph)))
        }
        ClientRequest::Command { project, request } => {
            command(bridge, profile, &project, request, read).await
        }
        _ => Err(unsupported()),
    }
}

fn encode(value: impl serde::Serialize) -> Result<Value, ClientError> {
    serde_json::to_value(value).map_err(|_| policy_refused())
}

fn unsupported() -> ClientError {
    refused(
        "native_operation_unavailable",
        "This control is not available for native execution yet.",
    )
}

async fn native_query(
    bridge: &Bridge,
    profile: ClientProfile,
    project: &ProjectKey,
    mut query: RequestEnvelope<CoreQuery>,
    read: &mut ReadIdentity,
) -> Result<ClientReply, ClientError> {
    if query
        .project_id
        .as_deref()
        .is_some_and(|id| id != project.project_id.as_str())
    {
        return Err(policy_refused());
    }
    query.project_id = Some(project.project_id.to_string());
    let board = match &query.body {
        CoreQuery::TasksBoard(target) if target.id == project.project_id.as_str() => true,
        CoreQuery::TasksPage(page) | CoreQuery::ProjectSnapshot(page)
            if page.target == project.project_id.as_str() =>
        {
            false
        }
        CoreQuery::History(_)
        | CoreQuery::HistoryEarlier(_)
        | CoreQuery::HistoryTail(_)
        | CoreQuery::HistoryPageCompact(_)
        | CoreQuery::HistoryTailCompact(_)
        | CoreQuery::HistoryStep(_)
        | CoreQuery::TaskGet(_)
        | CoreQuery::TaskState(_)
        | CoreQuery::TaskDescription(_) => false,
        CoreQuery::TasksBoard(_) | CoreQuery::TasksPage(_) | CoreQuery::ProjectSnapshot(_) => {
            return Err(policy_refused())
        }
        _ => return Err(unsupported()),
    };
    let value = call(
        bridge,
        profile,
        if board {
            "native.board"
        } else {
            "native.query"
        },
        encode(&query)?,
        false,
    )
    .await?;
    let reply: ReadReply = decode(value)?;
    let matches = match (&query.body, &reply.data) {
        (CoreQuery::TasksBoard(_), QueryReply::Board(page)) => {
            page.next_cursor.is_none() && page.high_watermark == reply.high_watermark
        }
        (CoreQuery::TasksPage(_) | CoreQuery::ProjectSnapshot(_), QueryReply::Tasks(page)) => {
            page.high_watermark == reply.high_watermark
        }
        (CoreQuery::TaskGet(t), QueryReply::Task(row))
        | (CoreQuery::TaskState(t), QueryReply::State(row)) => t.id == row.task_id,
        (CoreQuery::TaskDescription(t), QueryReply::TaskDescription(row)) => t.id == row.task_id,
        (
            CoreQuery::History(_)
            | CoreQuery::HistoryEarlier(_)
            | CoreQuery::HistoryTail(_)
            | CoreQuery::HistoryPageCompact(_)
            | CoreQuery::HistoryTailCompact(_)
            | CoreQuery::HistoryStep(_),
            QueryReply::History(_),
        ) => true,
        _ => false,
    };
    if !matches {
        return Err(ClientError::InvalidMessage);
    }
    bind_native(read, &reply, project)?;
    // A paged query names an execution or a saved task depending on use. Only
    // the dedicated follow has independently bound project/task/execution IDs.
    Ok(projection(read, ProjectionUpdate::Native(reply)))
}

async fn execution_decisions(
    bridge: &Bridge,
    profile: ClientProfile,
    read: &ReadIdentity,
    execution: &ExecutionKey,
    expected_revision: Option<&str>,
) -> Result<ClientReply, ClientError> {
    const PAGE_LIMIT: usize = 200;
    let mut revision = None;
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::HashSet::new();
    let mut seen_cursors = std::collections::HashSet::new();
    let mut decisions = Vec::new();
    for at in 0..PAGE_LIMIT {
        let wire = call(bridge, profile, "decisions.list", json!({
            "protocol":{"major":workspace_protocol::WIRE_MAJOR,"minor":workspace_protocol::WIRE_MINOR},
            "requestId":format!("decisions-{}-{at}", read.order),
            "projectId":execution.task.project.project_id,"operation":"decisions.list",
            "target":execution.execution_id,"cursor":cursor
        }), false).await?;
        let page = decision_page(wire, &execution.execution_id)
            .map_err(|_| ClientError::InvalidMessage)?;
        if let Some(expected) = revision.as_deref().or(expected_revision) {
            if expected != page.revision {
                return Err(ClientError::InvalidMessage);
            }
        }
        revision = Some(page.revision);
        for decision in page.rows {
            if !seen.insert(decision_identity(&decision).to_owned()) {
                return Err(ClientError::InvalidMessage);
            }
            decisions.push(decision);
        }
        let Some(next) = page.next_cursor else {
            return Ok(store(StoreInput::Decisions {
                read: read.clone(),
                revision: revision.expect("validated decision revision"),
                history_revision: expected_revision.map(str::to_owned),
                decisions,
            }));
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(ClientError::InvalidMessage);
        }
        cursor = Some(next);
    }
    Err(ClientError::InvalidMessage)
}

async fn sidebar(
    bridge: &Bridge,
    profile: ClientProfile,
    method: &str,
    message: Value,
    read: &ReadIdentity,
    mutation: bool,
) -> Result<ClientReply, ClientError> {
    let snapshot: Snapshot = decode(call(bridge, profile, method, message, mutation).await?)?;
    Ok(store(StoreInput::Sidebar {
        read: read.clone(),
        snapshot,
    }))
}

async fn helper(
    bridge: &Bridge,
    profile: ClientProfile,
    project: &ProjectKey,
    operation: &str,
    params: Value,
) -> Result<Value, ClientError> {
    read_helper(bridge, profile, Some(project), operation, params).await
}

async fn read_helper(
    bridge: &Bridge,
    profile: ClientProfile,
    project: Option<&ProjectKey>,
    operation: &str,
    params: Value,
) -> Result<Value, ClientError> {
    let mut message = json!({"op":operation, "params":params});
    if let Some(project) = project {
        message["projectId"] = json!(project.project_id);
    }
    let mut reply = call(bridge, profile, "machine.call", message, false).await?;
    match reply["ok"].as_bool() {
        Some(true) if reply.get("result").is_some() => Ok(reply["result"].take()),
        Some(false) => match (reply["code"].as_str(), reply["message"].as_str()) {
            (Some(code), Some(message)) if valid_id(code) && message.chars().count() <= 4000 => {
                Err(refused(code, message))
            }
            _ => Err(ClientError::InvalidMessage),
        },
        _ => Err(ClientError::InvalidMessage),
    }
}

fn validate_product(value: &Value, project: &ProjectKey) -> Result<(), ClientError> {
    if value["tasks"].as_object().is_none_or(|tasks| {
        tasks.iter().any(|(id, row)| {
            !valid_id(id)
                || !row.is_object()
                || row
                    .get("projectId")
                    .is_some_and(|p| p != project.project_id.as_str())
        })
    }) || value["sprints"].as_array().is_none_or(|sprints| {
        sprints.iter().any(|row| {
            row["id"].as_str().is_none_or(|id| !valid_id(id))
                || row["projectId"] != project.project_id.as_str()
                || row["taskIds"].as_array().is_none_or(|items| {
                    items
                        .iter()
                        .any(|id| id.as_str().is_none_or(|id| !valid_id(id)))
                })
        })
    }) {
        return Err(ClientError::InvalidMessage);
    }
    Ok(())
}

async fn repository_facts(
    bridge: &Bridge,
    profile: ClientProfile,
    project: &ProjectKey,
) -> Result<ClientReply, ClientError> {
    let repo = helper(bridge, profile, project, "repo.snapshot", json!({})).await?;
    repository_snapshot(&project.project_id, repo)
        .map(ClientReply::Repository)
        .map_err(|_| ClientError::InvalidMessage)
}

async fn project_facts(
    bridge: &Bridge,
    profile: ClientProfile,
    scope: ReadScope,
    read: &ReadIdentity,
    defer: bool,
) -> Result<ClientReply, ClientError> {
    let project = project_of(&scope).ok_or_else(policy_refused)?;
    let task: Option<&TaskKey> = match &scope {
        ReadScope::Task(task) => Some(task),
        ReadScope::Execution(ExecutionKey { task, .. }) => Some(task),
        _ => None,
    };
    let params = match task {
        // An older service ignores workerSummaryWithEdits and returns full
        // workers. workerSummaryOnly would also omit the recorded paths.
        Some(task) => json!({"taskIds":[task.task_id],"scoped":true,"defer":defer,
            "workerSummaryWithEdits":true,"verificationSummaryOnly":true,"planSummaryOnly":true}),
        None => json!({"taskIds":[],"defer":defer,"planSummaryOnly":true}),
    };
    let bundle = helper(bridge, profile, project, "product.facts", params).await?;
    let product = &bundle["product"];
    validate_product(product, project)?;
    let tasks = product["tasks"]
        .as_object()
        .ok_or(ClientError::InvalidMessage)?;
    let mut overlays = Vec::with_capacity(tasks.len());
    let mut plan = None;
    for (id, row) in tasks {
        if task.is_some_and(|task| task.task_id.as_str() != id) {
            return Err(ClientError::InvalidMessage);
        }
        let paths = task
            .and_then(|_| bundle["workers"].as_array())
            .map(|workers| {
                workers
                    .iter()
                    .filter(|w| w["taskId"] == id.as_str())
                    .flat_map(|w| w["result"]["edits"].as_array().into_iter().flatten())
                    .filter_map(|edit| edit["path"].as_str().map(str::to_owned))
                    .collect()
            });
        let overlay = task_overlay(id.as_str().into(), row, &product["comments"][id], paths)
            .map_err(|_| ClientError::InvalidMessage)?;
        if let ReadScope::Execution(key) = &scope {
            if !row["workerPlan"].is_null() {
                plan = Some(execution_plan(key, &row["workerPlan"], &bundle["workers"])?);
            }
            // A live task can have only task-level product facts even though
            // the bundle independently identifies its workers by execution.
            match overlay.execution_id.as_ref() {
                None if row["executionId"].is_null() => continue,
                Some(id) if id == &key.execution_id => {}
                _ => return Err(ClientError::InvalidMessage),
            }
        }
        overlays.push(overlay);
    }
    let workers = if let ReadScope::Execution(execution) = &scope {
        Some(execution_workers(execution, &bundle["workers"])?)
    } else {
        None
    };
    Ok(store(StoreInput::Facts(ScopedProjectFacts {
        read: read.clone(),
        facts: ProjectFacts {
            repository: ReadState::Unread,
            tasks: overlays,
        },
        workers,
        plan,
    })))
}

fn execution_plan(
    execution: &ExecutionKey,
    raw: &Value,
    workers: &Value,
) -> Result<TaskPlan, ClientError> {
    let mut plan: TaskPlan = decode(raw.clone())?;
    if plan.nodes.is_empty()
        && !matches!((plan.done, plan.total), (Some(done), Some(total)) if done <= total && total > 0)
    {
        return Err(ClientError::InvalidMessage);
    }
    plan.results = workers
        .as_array()
        .ok_or(ClientError::InvalidMessage)?
        .iter()
        .filter(|row| {
            row["taskId"] == execution.task.task_id.as_str()
                && row["executionId"] == execution.execution_id.as_str()
        })
        .filter_map(|row| {
            Some((
                row["id"].as_str()?.to_owned(),
                crate::model::PlanResult {
                    summary: row["result"]["summary"].as_str()?.to_owned(),
                    report_id: row["result"]["reportId"].as_str().map(str::to_owned),
                },
            ))
        })
        .collect();
    Ok(plan)
}

fn execution_workers(execution: &ExecutionKey, rows: &Value) -> Result<Vec<Worker>, ClientError> {
    let rows = rows.as_array().ok_or(ClientError::InvalidMessage)?;
    let mut ids = std::collections::HashSet::new();
    rows.iter()
        .filter(|row| {
            row["taskId"] == execution.task.task_id.as_str()
                && row["executionId"] == execution.execution_id.as_str()
        })
        .map(|row| {
            let id = row["id"]
                .as_str()
                .filter(|id| valid_id(id) && ids.insert(*id))
                .ok_or(ClientError::InvalidMessage)?;
            let optional = |key: &str| row[key].as_str().map(str::to_owned);
            // A plan replacement can keep the execution id. Preserve historical
            // outcomes, but never publish the old assignment as live work.
            let status =
                serde_json::from_value(row["status"].clone()).unwrap_or(WorkerStatus::Unknown);
            let historical =
                row["stale"] == true || row["superseded"] == true || !row["replacedIn"].is_null();
            let retired =
                historical && matches!(status, WorkerStatus::Working | WorkerStatus::WaitingYou);
            Ok(Worker {
                id: id.into(),
                runtime_attempt_id: optional("runtimeAttemptId"),
                role: optional("role").ok_or(ClientError::InvalidMessage)?,
                role_label: optional("roleLabel"),
                status: if retired {
                    WorkerStatus::Unknown
                } else {
                    status
                },
                goal: optional("goal").ok_or(ClientError::InvalidMessage)?,
                now: if retired { None } else { optional("now") },
                waits_for: if retired { None } else { optional("waitsFor") },
                // Worker summaries are not digest-bound execution results.
                result: None,
            })
        })
        .collect()
}

async fn command(
    bridge: &Bridge,
    profile: ClientProfile,
    project: &ProjectKey,
    request: RequestEnvelope<CoreCommand>,
    read: &mut ReadIdentity,
) -> Result<ClientReply, ClientError> {
    request.validate().map_err(|_| policy_refused())?;
    if request
        .project_id
        .as_deref()
        .is_some_and(|id| id != project.project_id.as_str())
    {
        return Err(policy_refused());
    }
    // The Core enum includes planned RPCs. The service does not expose
    // native.command. Only adapt fields with an exact current wire meaning.
    let (method, target, payload, version) = match &request.body {
        CoreCommand::TaskCreate(text)
            if text.task_id == project.project_id.as_str()
                && request.expected_owner_epoch.is_none()
                && request.expected_version.is_none_or(|v| v.get() == 0) =>
        {
            (
                "tasks.create",
                project.project_id.as_str(),
                json!({"description":text.description}),
                json!("0"),
            )
        }
        CoreCommand::TaskStart(task) if request.expected_owner_epoch.is_none() => (
            "tasks.start",
            task.id.as_str(),
            json!({}),
            json!(request.expected_version.ok_or_else(policy_refused)?),
        ),
        _ => return Err(unsupported()),
    };
    let raw = call(bridge, profile, method, json!({
        "protocol": {"major":workspace_protocol::WIRE_MAJOR,"minor":workspace_protocol::WIRE_MINOR},
        "requestId":request.request_id,"projectId":project.project_id,"actorId":"workspace-owner",
        "target":target,"operation":method,"expectedVersion":version,"ownerEpoch":null,"payload":payload
    }), true).await?;
    if workspace_protocol::validate("Receipt", &raw).is_err()
        || raw["requestId"] != request.request_id
        || (method != "tasks.create" && raw["target"] != target)
    {
        return Err(ClientError::OutcomeUnknown);
    }
    read.version =
        Some(decode(raw["entityVersion"].clone()).map_err(|_| ClientError::OutcomeUnknown)?);
    let receipt =
        workspace_protocol::Receipt::try_from(raw).map_err(|_| ClientError::OutcomeUnknown)?;
    Ok(ClientReply::WireReceipt(receipt))
}

pub(crate) fn conversation(
    read: &ReadIdentity,
    page: workspace_protocol::read::ReadPage<workspace_protocol::read::HistoryRow>,
    decisions: Option<Vec<crate::model::Decision>>,
) -> ClientReply {
    store(StoreInput::Conversation(ConversationUpdate {
        read: read.clone(),
        page,
        decisions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::{ClientEvent, InboxError, WorkspaceClient},
        transport::{RuntimeClient, RuntimeConfig},
    };
    use std::{
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };
    use workspace_client::{
        frames::{read_frame, write_frame},
        BoxFuture, Connector, Stream,
    };

    struct ParserPeer;
    impl Connector for ParserPeer {
        fn connect(&self) -> BoxFuture<'_, Result<Stream, String>> {
            Box::pin(async {
                let (client, mut server) = tokio::io::duplex(8192);
                tokio::spawn(async move {
                    let request = read_frame(&mut server).await.unwrap();
                    let value = match request["method"].as_str() {
                        Some("sidebar.read") => json!({
                            "initialized":true,"marks":[{"row":"t:parser-thread","code":"0123456789abcdef"}]
                        }),
                        Some("projects.list") => json!([]),
                        _ => json!({"subscribed":true}),
                    };
                    let _ = write_frame(
                        &mut server,
                        &json!({
                            "jsonrpc":"2.0","id":request["id"],"result":value
                        }),
                    )
                    .await;
                });
                Ok(Box::new(client) as Stream)
            })
        }
    }

    #[test]
    fn execution_workers_retire_old_assignments_within_the_same_run() {
        let execution = ExecutionKey {
            task: TaskKey {
                project: ProjectKey {
                    machine_id: "local".into(),
                    project_id: "p".into(),
                },
                task_id: "t".into(),
            },
            execution_id: "run".into(),
        };
        let mut rows = json!([]);
        for marker in ["stale", "superseded", "replacedIn", "current", "completed"] {
            let mut row = json!({
                "taskId":"t", "executionId":"run", "id":marker, "role":"general",
                "goal":"Review", "status":"working", "now":"Reading"
            });
            match marker {
                "current" => {}
                "completed" => {
                    row["status"] = json!("completed");
                    row["superseded"] = json!(true);
                }
                "replacedIn" => row[marker] = json!(2),
                _ => row[marker] = json!(true),
            }
            rows.as_array_mut().unwrap().push(row);
        }
        let workers = execution_workers(&execution, &rows).unwrap();
        assert!(workers[..3]
            .iter()
            .all(|w| w.status == WorkerStatus::Unknown && w.now.is_none()));
        assert_eq!(workers[3].status, WorkerStatus::Working);
        assert_eq!(workers[4].status, WorkerStatus::Completed);
    }

    #[test]
    fn typed_response_parser_runs_on_the_worker_not_the_calling_thread() {
        let (send, receive) = std::sync::mpsc::channel();
        PARSER_THREAD.set(send).unwrap();
        let machine = MachineId::from("fixture-machine");
        let (client, mut inbox) = RuntimeClient::with_connector(
            machine.clone(),
            ClientProfile::Desktop,
            Arc::new(ParserPeer),
            RuntimeConfig::default(),
        )
        .unwrap();
        let id = client
            .try_submit(ClientRequest::SidebarRead {
                project: ProjectKey {
                    machine_id: machine,
                    project_id: "fixture-project".into(),
                },
            })
            .unwrap();
        let parser = receive
            .recv_timeout(Duration::from_secs(3))
            .expect("typed decoder did not run");
        assert_ne!(parser, thread::current().id());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match inbox.try_recv() {
                Ok(ClientEvent::Reply {
                    request, result, ..
                }) if request == id => {
                    assert!(matches!(result, Ok(ClientReply::Store(_))));
                    return;
                }
                Ok(_) | Err(InboxError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2))
                }
                _ => panic!("missing decoded sidebar result"),
            }
        }
    }
}

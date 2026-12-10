//! Task menu availability and inert, scoped intents for the shell.
use super::{
    git_actions::{archive_blocked, archive_label, git_items, GitContext, GitItemId, Operation},
    review::{acceptance, in_conflict, integration_facts},
    sprint::{automatic_queue, member, order_of},
    sprint_blockers::sprint_output_wait,
};
use crate::{
    model::*,
    nav::router::{CodeSpot, Route},
    store::{
        live_graph::{graph_key, LiveGraphKey, LiveGraphState},
        selectors::{revision_held, ColumnId},
        session_model::{
            composer_mode, resume_state, unconfirmed_state, ComposerMode, ResumeAction,
            SessionModel, UnconfirmedKind,
        },
        TaskView, WorkspaceIndex,
    },
};

use crate::store::session_model::NOT_CONFIRMED;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskActionId {
    Open,
    Preview,
    Answer,
    Review,
    ReviewResult,
    Needed,
    Edit,
    Start,
    Stop,
    Continue,
    Resume,
    ConfirmStop,
    Rework,
    Close,
    ExternalDone,
    DeleteWorktree,
    Archive,
    Pin,
    Update,
    ViewPr,
    OpenEditor,
    CopyBranch,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionGroup {
    Task,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reveal {
    Answer,
    Result,
    Needed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseChoice {
    AlreadyInTarget,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReworkBinding {
    pub expected_version: String,
    pub execution_id: Option<ExecutionId>,
    pub owner_epoch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskIntent {
    Navigate(Route),
    Select,
    Reveal(Reveal),
    Edit,
    Send(Operation),
    Stop,
    Rework(ReworkBinding),
    Close(Option<CloseChoice>),
    ConfirmDeleteWorktree {
        note: &'static str,
        pending: &'static str,
    },
    Archive,
    TogglePin,
    ConfirmUpdate,
    ViewPr,
    OpenEditor {
        checkout: Option<String>,
    },
    CopyBranch(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAction {
    pub task: TaskKey,
    pub id: TaskActionId,
    pub label: String,
    pub icon: &'static str,
    pub enabled: bool,
    pub why: Option<String>,
    pub keys: Option<&'static str>,
    pub sub: Option<String>,
    pub danger: bool,
    pub group: ActionGroup,
    intent: TaskIntent,
}
impl TaskAction {
    /// A disabled row cannot hand an intent to the dispatcher.
    pub fn intent(&self) -> Option<&TaskIntent> {
        self.enabled.then_some(&self.intent)
    }
}

/// The shell supplies local choices/labels and a read-only command policy.
pub struct ActionScope<'a> {
    pub session: Option<&'a SessionModel>,
    pub index: &'a WorkspaceIndex,
    /// Optional graph with the key carried by its actual read demand.
    pub graph: Option<(&'a LiveGraphKey, &'a LiveGraphState)>,
    pub repo: Option<&'a ProjectRepository>,
    pub inspectable: bool,
    pub pinned: bool,
    pub opener_blocked: Option<&'a str>,
    pub opener_label: &'a str,
    pub confirm_stop_label: &'a str,
    pub delete_worktree_title: &'a str,
    pub worktree_unavailable: &'a str,
    pub no_task_worktrees: &'a str,
    pub task_worktrees: bool,
    pub gate: &'a dyn Fn(Operation) -> Option<String>,
    pub offered: &'a dyn Fn(Operation) -> bool,
}

fn warning(v: &TaskView, code: &str) -> bool {
    v.task
        .projection
        .as_ref()
        .is_some_and(|p| p.warnings.iter().any(|w| w == code))
}

fn phase(v: &TaskView) -> Option<&str> {
    v.task.projection.as_ref().map(|p| p.phase.as_str())
}

fn raw_task_route(v: &TaskView, sub: Option<&str>) -> Route {
    Route::Task {
        machine: v.key.project.machine_id.to_string(),
        task: v.key.task_id.to_string(),
        tab: sub.map(|_| "changes".into()),
        worker: None,
        live: false,
        sub: sub.map(str::to_owned),
        spot: CodeSpot::default(),
    }
}

pub fn automatic_acceptance_hold(v: &TaskView) -> bool {
    if v.unknown {
        return false;
    }
    let Some(hold) = v
        .sprint
        .as_deref()
        .and_then(automatic_queue)
        .filter(|q| q.needs_owner && q.task_id.as_ref() == Some(&v.key.task_id))
    else {
        return false;
    };
    let status = v.task.status;
    if status == Some(TaskStatus::ReadyToMerge)
        && hold.kind == QueueHoldKind::OwnerIntegration
        && hold.code == "owner_accepted"
    {
        return true;
    }
    if hold.kind != QueueHoldKind::SettlementBlocked
        || !matches!(status, Some(TaskStatus::Review | TaskStatus::ReadyToMerge))
    {
        return false;
    }
    matches!(
        hold.code.as_str(),
        "stale_result" | "workspace_drift" | "task_content_unknown" | "task_files_changed"
    ) || hold.code == "automatic_acceptance_blocked"
        && (acceptance(v).is_none()
            || acceptance(v).is_some_and(|a| a.automatic == Some(true)) && v.stale_result())
}

pub fn task_route(v: &TaskView) -> Route {
    let conflict = matches!(
        v.presentation().conflict,
        Some(ConflictState::Conflict | ConflictState::Failed)
    );
    raw_task_route(
        v,
        (automatic_acceptance_hold(v) && conflict).then_some("conflict"),
    )
}

fn needs_owner(v: &TaskView) -> bool {
    if v.unknown
        || v.task.status == Some(TaskStatus::ClosedUnverified)
        || v.presentation().archive.is_some()
    {
        return false;
    }
    if let Some(s) = &v.sprint {
        if let Some(q) = automatic_queue(s).filter(|q| {
            q.next_actor.is_some()
                && q.task_id.as_ref() == Some(&v.key.task_id)
                && s.queue_state == QueueState::Paused
        }) {
            return q.next_actor == Some(HoldActor::Owner);
        }
        if s.run_mode != SprintRunMode::Manual && s.queue_state == QueueState::Running {
            return false;
        }
    }
    v.task.status == Some(TaskStatus::Failed)
        && v.overlay
            .as_ref()
            .and_then(|o| o.review.as_ref())
            .is_some_and(|r| {
                r.next_actor == Some(HoldActor::Owner)
                    && r.owner_actions.as_ref().is_some_and(|a| !a.is_empty())
            })
}
fn review_dead_end(v: &TaskView) -> bool {
    if matches!(
        v.task.status,
        Some(TaskStatus::Done | TaskStatus::ClosedUnverified)
    ) || v.presentation().archive.is_some()
        || matches!(phase(v), Some("verification" | "finalizing" | "result"))
    {
        return false;
    }
    v.task
        .projection
        .as_ref()
        .and_then(|p| p.automatic_continuation.as_ref()?.get("reviewDeadEnd"))
        .is_some_and(|d| {
            d.get("item")
                .and_then(|i| i.as_str())
                .is_some_and(|s| !s.trim().is_empty())
                && d.get("count")
                    .and_then(|c| c.as_f64())
                    .is_some_and(|n| n >= 2.0)
        })
}

pub fn rework_binding(v: &TaskView) -> Option<ReworkBinding> {
    let f = v.presentation();
    if f.archive.is_some()
        || v.column == ColumnId::Archive
        || v.unknown
        || v.offline()
        || f.rework_available != Some(true)
    {
        return None;
    }
    let expected_version = f.rework_version.clone()?;
    let execution_id = f.rework_execution_id.clone()?;
    let owner_epoch = f.rework_owner_epoch.clone()?;
    (execution_id.is_some() == owner_epoch.is_some()).then_some(ReworkBinding {
        expected_version,
        execution_id,
        owner_epoch,
    })
}

pub fn stop_task_blocked(v: &TaskView) -> Option<String> {
    if !matches!(
        v.task.status,
        Some(TaskStatus::Working | TaskStatus::NeedsYou)
    ) {
        Some("This task is not running".into())
    } else if v.unknown {
        Some(NOT_CONFIRMED.into())
    } else {
        offline_reason(v)
    }
}
fn offline_reason(v: &TaskView) -> Option<String> {
    v.offline().then(|| {
        v.machine.as_ref().map_or_else(
            || NOT_CONFIRMED.into(),
            |m| format!("{} is offline", m.name),
        )
    })
}
fn close_blocked(
    v: &TaskView,
    m: Option<&SessionModel>,
    mode: ComposerMode,
) -> Option<&'static str> {
    if mode == ComposerMode::Stopping {
        Some("Available once every worker is confirmed as stopped")
    } else if mode == ComposerMode::Offline
        || mode == ComposerMode::Unconfirmed
            && !m.and_then(unconfirmed_state).is_some_and(|s| s.closable)
    {
        Some(NOT_CONFIRMED)
    } else if mode == ComposerMode::Archived {
        Some("Restore the task first")
    } else if mode == ComposerMode::Closed {
        Some("This task is already closed")
    } else if v
        .presentation()
        .integration
        .as_ref()
        .is_some_and(|i| i.method == IntegrationMethod::Squash)
    {
        Some("This task is already merged")
    } else if in_conflict(v) {
        Some("A merge is in progress. Abort it first")
    } else if v.presentation().conflict.is_none() {
        Some(NOT_CONFIRMED)
    } else {
        None
    }
}
fn external_done_blocked(
    v: &TaskView,
    session: Option<&SessionModel>,
    mode: ComposerMode,
) -> Option<&'static str> {
    let automatic_pause = v
        .task
        .projection
        .as_ref()
        .and_then(|p| p.automatic_continuation.as_ref()?.get("pause"))
        .is_some_and(|p| p.is_object());
    if v.task.status == Some(TaskStatus::Paused) && !automatic_pause
        || warning(v, "external_close_waiting_for_exit")
    {
        if v.task.execution_id.is_none() || v.task.source_version.is_none() || v.offline() {
            return Some("Refresh the task to confirm its current execution.");
        }
        if warning(v, "contradictory_evidence") {
            return Some("This task's execution cannot be confirmed.");
        }
        if matches!(mode, ComposerMode::Archived | ComposerMode::Closed) || in_conflict(v) {
            return close_blocked(v, session, mode);
        }
        return None;
    }
    if v.process() != Some(ProcessState::Stopped)
        || matches!(
            v.task.status,
            Some(TaskStatus::Working | TaskStatus::NeedsYou | TaskStatus::Stopping)
        )
    {
        Some("Stop the task and wait for every worker to stop first.")
    } else {
        close_blocked(v, session, mode)
    }
}

/// Resolves the hydrated binding against only its owning project's repository.
pub fn task_checkout<'a>(
    v: &TaskView,
    repo: Option<&'a ProjectRepository>,
) -> Option<&'a RepositoryCheckout> {
    let repo = repo.filter(|r| r.project_id == v.key.project.project_id)?;
    match v.checkout()? {
        Checkout::Main { .. } => repo.checkouts.iter().find(|c| c.kind == CheckoutKind::Main),
        Checkout::Worktree {
            id, unavailable, ..
        } if *unavailable != Some(true) => repo.checkouts.iter().find(|c| {
            c.kind == CheckoutKind::Worktree
                && id.as_ref().map_or_else(
                    || c.task_id.as_ref() == Some(&v.key.task_id),
                    |id| id == &c.id,
                )
        }),
        _ => None,
    }
}

fn draft_start_blocked(view: &TaskView, ws: &ActionScope<'_>) -> Option<&'static str> {
    let sprint = view.sprint.as_deref();
    let task = &view.key.task_id;
    if let Some(s) = sprint {
        let key = SprintKey {
            project: view.key.project.clone(),
            sprint_id: s.id.clone(),
        };
        if ws
            .graph
            .and_then(|(bound, graph)| {
                graph
                    .confirmed()
                    .filter(|g| g.sprint_id == s.id && *bound == graph_key(ws.index, &key, s))
            })
            .is_some_and(|g| revision_held(g).contains(task))
        {
            return Some("A sprint revision holds this task back. Apply or reject it on the sprint page first");
        }
        let pending = order_of(ws.index, &key, s)
            .and_then(|o| o.not_started.iter().find(|p| &p.task_id == task));
        if sprint_output_wait(s, task, pending).is_some_and(|s| !s.is_empty()) {
            return Some("Start is controlled by its dependencies or the sprint queue");
        }
    }
    let Some(deps) = &view.task.dependencies else {
        return Some(NOT_CONFIRMED);
    };
    if deps.iter().any(|id| {
        let candidate = if let Some(s) = sprint {
            member(
                ws.index,
                &SprintKey {
                    project: view.key.project.clone(),
                    sprint_id: s.id.clone(),
                },
                id,
            )
        } else {
            ws.index.task(&TaskKey {
                project: view.key.project.clone(),
                task_id: id.clone(),
            })
        };
        candidate.is_none_or(|v| !v.dependency_ready(sprint.map(|s| s.run_mode)))
    }) || view.fact.icon == "hourglass"
    {
        return Some("Start is controlled by its dependencies or the sprint queue");
    }
    None
}

pub fn task_actions_for(v: &TaskView, ws: &ActionScope<'_>) -> Vec<TaskAction> {
    use TaskActionId as Id;
    use TaskIntent as Intent;
    let session = ws
        .session
        .filter(|m| m.view.key == v.key && m.view.task.execution_id == v.task.execution_id);
    let mode = session.map_or_else(|| composer_mode(v), |m| m.mode);
    let resume = resume_state(v);
    let repo = ws.repo.filter(|r| r.project_id == v.key.project.project_id);
    let checkout = task_checkout(v, repo);
    let unknown = || v.unknown.then(|| NOT_CONFIRMED.into());
    let gate = |op, why: Option<String>| why.or_else(|| (ws.gate)(op));
    let mut rows = Vec::new();
    let mut add = |id, label: &str, icon, intent, why: Option<String>, keys, sub, danger, group| {
        rows.push(TaskAction {
            task: v.key.clone(),
            id,
            label: label.into(),
            icon,
            intent,
            enabled: why.as_ref().is_none_or(String::is_empty),
            why,
            keys,
            sub,
            danger,
            group,
        });
    };
    let task_group = ActionGroup::Task;
    let workspace = ActionGroup::Workspace;
    add(
        Id::Open,
        "Open task",
        "arrow-right",
        Intent::Navigate(task_route(v)),
        None,
        None,
        None,
        false,
        task_group,
    );
    add(
        Id::Preview,
        "Preview in Inspector",
        "eye",
        Intent::Select,
        (!ws.inspectable).then(|| "This screen has no inspector".into()),
        Some("Space"),
        None,
        false,
        task_group,
    );
    let open = session.map_or(0, |m| m.open.len());
    let answering = mode == ComposerMode::Live
        && v.presentation().conflict == Some(ConflictState::None)
        && (open > 0 || v.column == ColumnId::Needs && phase(v) != Some("recovery"));
    if answering {
        add(
            Id::Answer,
            "Answer",
            "message",
            Intent::Reveal(Reveal::Answer),
            None,
            None,
            None,
            false,
            task_group,
        );
    }
    if mode == ComposerMode::Review && v.task.status == Some(TaskStatus::Review) {
        let no_git = v.has_git == Some(false);
        add(
            Id::Review,
            if no_git {
                "Review result"
            } else {
                "Review changes"
            },
            "check",
            if no_git {
                Intent::Reveal(Reveal::Result)
            } else {
                Intent::Navigate(raw_task_route(v, Some("diff")))
            },
            None,
            None,
            None,
            false,
            task_group,
        );
    }
    if automatic_acceptance_hold(v) {
        add(
            Id::ReviewResult,
            "Review result",
            "check",
            Intent::Navigate(task_route(v)),
            None,
            None,
            None,
            false,
            task_group,
        );
    }
    let unconfirmed = session.and_then(unconfirmed_state).map(|s| s.kind);
    let working = session.map_or_else(
        || v.running > 0 || v.task.status == Some(TaskStatus::Working) && v.resource_wait.is_none(),
        SessionModel::working_now,
    );
    let needed = matches!(
        unconfirmed,
        Some(UnconfirmedKind::ExitUnconfirmed | UnconfirmedKind::Records)
    ) || if needs_owner(v) && !working {
        open == 0 || !answering
    } else {
        open == 0 && !working && review_dead_end(v) && mode != ComposerMode::Unconfirmed
    };
    if needed {
        add(
            Id::Needed,
            "See what is needed",
            "help",
            Intent::Reveal(Reveal::Needed),
            None,
            None,
            None,
            false,
            task_group,
        );
    }
    let facts = v.presentation();
    let status = v.task.status;
    if v.task.execution_id.is_none()
        && status == Some(TaskStatus::Draft)
        && v.process() == Some(ProcessState::Stopped)
        && facts.archive.is_none()
        && facts.closed_as.is_none()
    {
        add(
            Id::Edit,
            "Edit task…",
            "pencil",
            Intent::Edit,
            gate(Operation::EditTask, unknown()),
            None,
            None,
            false,
            task_group,
        );
    }
    if status == Some(TaskStatus::Draft) {
        let blocker = unknown().or_else(|| draft_start_blocked(v, ws).map(str::to_owned));
        add(
            Id::Start,
            "Start",
            "play",
            Intent::Send(Operation::StartTask),
            gate(Operation::StartTask, blocker),
            None,
            None,
            false,
            task_group,
        );
    }
    add(
        Id::Stop,
        "Stop",
        "stop",
        Intent::Stop,
        gate(Operation::StopTask, stop_task_blocked(v)),
        Some("Ctrl+."),
        None,
        false,
        task_group,
    );
    let action = resume.as_ref().and_then(|r| r.action);
    if action == Some(ResumeAction::RetryTask) {
        add(
            Id::Continue,
            "Continue",
            "play",
            Intent::Send(Operation::RetryTask),
            gate(Operation::RetryTask, unknown()),
            None,
            None,
            false,
            task_group,
        );
    }
    let resume_reason = match action {
        Some(ResumeAction::ContinueTask) => unknown(),
        Some(ResumeAction::RetryTask) => Some(
            "This task is not paused. Use Continue task to go on from the recorded state".into(),
        ),
        None => Some(
            resume
                .and_then(|r| (!r.why.is_empty()).then_some(r.why))
                .unwrap_or_else(|| "This task is not paused".into()),
        ),
    };
    add(
        Id::Resume,
        "Resume",
        "play",
        Intent::Send(Operation::ContinueTask),
        gate(Operation::ContinueTask, resume_reason),
        None,
        None,
        false,
        task_group,
    );
    if status == Some(TaskStatus::Stopping) {
        add(
            Id::ConfirmStop,
            ws.confirm_stop_label,
            "check",
            Intent::Send(Operation::ConfirmStop),
            gate(Operation::ConfirmStop, offline_reason(v)),
            None,
            None,
            false,
            task_group,
        );
    }
    if let Some(binding) = rework_binding(v) {
        add(
            Id::Rework,
            "Return for rework",
            "message",
            Intent::Rework(binding),
            gate(Operation::ReworkTask, None),
            None,
            None,
            false,
            task_group,
        );
    }
    let already_in_target = mode == ComposerMode::Review
        && status == Some(TaskStatus::ReadyToMerge)
        && integration_facts(v).is_some_and(|g| g.already_in_target);
    add(
        Id::Close,
        "Close task…",
        "x",
        Intent::Close(already_in_target.then_some(CloseChoice::AlreadyInTarget)),
        gate(
            Operation::CloseTask,
            close_blocked(v, session, mode).map(str::to_owned),
        ),
        None,
        None,
        false,
        task_group,
    );
    if !v.unknown && status != Some(TaskStatus::Done) && v.column != ColumnId::ClosedUnverified {
        add(
            Id::ExternalDone,
            "Done outside the app…",
            "check",
            Intent::Close(Some(CloseChoice::External)),
            gate(
                Operation::CloseTask,
                external_done_blocked(v, session, mode).map(str::to_owned),
            ),
            None,
            None,
            false,
            task_group,
        );
    }
    let worktree = matches!(v.checkout(), Some(Checkout::Worktree { .. }));
    if v.has_git != Some(false) && facts.archive.is_none() {
        if let Some(Checkout::Worktree {
            cleanup_retry_ready,
            ..
        }) = v
            .checkout()
            .filter(|c| matches!(c,Checkout::Worktree { id:Some(id),.. } if !id.is_empty()))
        {
            let cleanup = match cleanup_retry_ready {
                Some(true) => None,
                Some(false) => Some("Worktree cleanup is unavailable."),
                None => match checkout {
                    None => Some(ws.worktree_unavailable),
                    Some(c) if !c.files.is_empty() => {
                        Some("Commit or remove uncommitted files first.")
                    }
                    _ => None,
                },
            };
            let why = unknown().or_else(|| {
                {
                    if !ws.task_worktrees {
                        Some(ws.no_task_worktrees)
                    } else if v.process() != Some(ProcessState::Stopped) {
                        Some("Stop the task and wait for its workers first.")
                    } else if facts
                        .merge
                        .as_ref()
                        .is_some_and(|m| m.finished != Some(true))
                    {
                        Some("Finish or abort the merge first.")
                    } else {
                        cleanup
                    }
                }
                .map(str::to_owned)
            });
            add(Id::DeleteWorktree,ws.delete_worktree_title,"trash",Intent::ConfirmDeleteWorktree {
                note:"Close this task and remove its clean worktree folder. The branch and main project folder are kept. If safe removal cannot be confirmed, the worktree is kept.",
                pending:"Closing task…",
            },gate(Operation::CloseTask,why),None,None,true,task_group);
        }
    }
    add(
        Id::Archive,
        archive_label(v),
        "archive",
        Intent::Archive,
        gate(Operation::ArchiveTask, archive_blocked(v)),
        None,
        None,
        false,
        task_group,
    );
    add(
        Id::Pin,
        if ws.pinned { "Unpin" } else { "Pin" },
        "pin",
        Intent::TogglePin,
        None,
        None,
        None,
        false,
        task_group,
    );
    if v.has_git != Some(false) {
        let git = GitContext {
            checkout,
            repo,
            task: Some(v),
            mode: Some(mode),
            running: None,
            progress: None,
            gate: ws.gate,
            offered: ws.offered,
        };
        for item in git_items(&git) {
            match item.id {
                GitItemId::Update => add(
                    Id::Update,
                    &item.label,
                    item.icon,
                    Intent::ConfirmUpdate,
                    item.why,
                    None,
                    None,
                    false,
                    task_group,
                ),
                GitItemId::ViewPr => add(
                    Id::ViewPr,
                    &item.label,
                    item.icon,
                    Intent::ViewPr,
                    item.why,
                    None,
                    None,
                    false,
                    task_group,
                ),
                _ => {}
            }
        }
    }
    let missing = v.has_git != Some(false) && worktree && checkout.is_none();
    add(
        Id::OpenEditor,
        ws.opener_label,
        "external",
        Intent::OpenEditor {
            checkout: checkout.map(|c| c.id.clone()),
        },
        ws.opener_blocked
            .or_else(|| missing.then_some("Worktree unavailable"))
            .map(str::to_owned),
        None,
        (ws.opener_blocked.is_none() && missing)
            .then(|| "This task’s worktree is no longer available. Refresh the project.".into()),
        false,
        workspace,
    );
    if v.has_git != Some(false) {
        if let Some(Checkout::Main { branch } | Checkout::Worktree { branch, .. }) = v.checkout() {
            add(
                Id::CopyBranch,
                "Copy branch",
                "branch",
                Intent::CopyBranch(branch.clone()),
                None,
                None,
                None,
                false,
                workspace,
            );
        }
    }
    add(
        Id::Diagnostics,
        "Diagnostics",
        "help",
        Intent::Navigate(Route::Settings {
            machine: Some(v.key.project.machine_id.to_string()),
            section: "diagnostics".into(),
            page: None,
            server: None,
            tab: None,
        }),
        None,
        None,
        None,
        false,
        workspace,
    );
    rows
}

/// Use a task-scoped key so moving to another task cannot reuse its intents.
pub type TaskActionKey = (TaskKey, TaskActionId);
pub fn reconcile_actions(
    rows: &mut crate::diff::KeyedRows<TaskActionKey, TaskAction>,
    view: &TaskView,
    scope: &ActionScope<'_>,
) -> crate::diff::ChangeSet<TaskActionKey, TaskAction> {
    super::reconcile_rows(rows, task_actions_for(view, scope), |a| {
        (a.task.clone(), a.id)
    })
    .expect("task menu emits each action at most once")
}

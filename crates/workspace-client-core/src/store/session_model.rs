use super::selectors::{
    automatic_status_fact, decision_open, owner_integration, ready_step, status_word, ColumnId,
    Fact, TaskView, WorkspaceIndex,
};
use super::store::StoreSnapshot;
use crate::{
    model::*,
    views::{review::accepted_version_suffix, status_text::in_task},
};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerFace {
    pub label: String,
    pub tone: &'static str,
    pub icon: &'static str,
    pub spin: bool,
}

fn face(
    label: impl Into<String>,
    tone: &'static str,
    icon: &'static str,
    spin: bool,
) -> WorkerFace {
    WorkerFace {
        label: label.into(),
        tone,
        icon,
        spin,
    }
}

pub fn worker_face(status: WorkerStatus) -> WorkerFace {
    use WorkerStatus::*;
    match status {
        Working => face("Working", "st-run", "loader", true),
        WaitingYou => face("Waiting for you", "st-warn", "question", false),
        Pending => face("Waiting", "st-idle", "hourglass", false),
        NotStarted => face("Not started", "st-idle", "circle", false),
        Paused => face("Stopped", "st-idle", "pause", false),
        Unknown => face("Not confirmed", "st-warn", "help", false),
        Completed => face("Finished", "st-ok", "check-circle", false),
        Failed => face("Failed", "st-bad", "x-circle", false),
        Cancelled => face("Cancelled", "st-idle", "x-circle", false),
    }
}

pub fn worker_state(worker: &Worker) -> WorkerFace {
    if let Some(wait) = worker.waits_for.as_deref() {
        return face(wait, "st-warn", "hourglass", false);
    }
    if worker.status == WorkerStatus::Completed {
        let failed = worker
            .result
            .iter()
            .flat_map(|r| &r.checks)
            .filter(|check| check.outcome == CheckOutcome::Failed)
            .count();
        if failed > 0 {
            return face(
                format!(
                    "{failed} check{} failed",
                    if failed == 1 { "" } else { "s" }
                ),
                "st-bad",
                "x-circle",
                false,
            );
        }
    }
    worker_face(worker.status)
}

pub fn worker_label(worker: &Worker) -> String {
    if let Some(label) = worker
        .role_label
        .as_ref()
        .filter(|label| !label.is_empty() && **label != worker.role)
    {
        return label.clone();
    }
    let text = worker
        .role
        .split(|ch: char| ch == '-' || ch == '_' || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = text.chars();
    chars
        .next()
        .map(|ch| format!("{}{}", ch.to_uppercase(), chars.as_str()))
        .unwrap_or_else(|| worker.role.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMode {
    Live,
    Paused,
    Stopping,
    Draft,
    Review,
    Closed,
    Ended,
    Archived,
    Offline,
    Unconfirmed,
    Automatic,
}

pub const NOT_CONFIRMED: &str = "Unavailable until this task's state is confirmed";

fn warning(view: &TaskView, code: &str) -> bool {
    view.task
        .projection
        .as_ref()
        .is_some_and(|p| p.warnings.iter().any(|w| w == code))
}

fn phase(view: &TaskView) -> Option<&str> {
    view.task.projection.as_ref().map(|p| p.phase.as_str())
}

fn automatic_pause(view: &TaskView) -> Option<&serde_json::Value> {
    view.task
        .projection
        .as_ref()?
        .automatic_continuation
        .as_ref()?
        .get("pause")
        .filter(|pause| pause.is_object())
}

fn automatic_recovery(view: &TaskView) -> bool {
    phase(view) == Some("recovery")
        && view.task.status == Some(TaskStatus::Working)
        && view
            .task
            .projection
            .as_ref()
            .is_some_and(|p| p.wait_reason.as_deref() == Some("automatic_continuation_pending"))
}

pub fn composer_mode(view: &TaskView) -> ComposerMode {
    if view.column == ColumnId::Archive {
        return ComposerMode::Archived;
    }
    if view.offline() {
        return ComposerMode::Offline;
    }
    if view.unknown && view.task.status != Some(TaskStatus::Stopping) {
        return ComposerMode::Unconfirmed;
    }
    if view.owner_decision.is_some() {
        return ComposerMode::Live;
    }
    if automatic_recovery(view) {
        return ComposerMode::Automatic;
    }
    match view.task.status {
        Some(TaskStatus::Working | TaskStatus::NeedsYou) => ComposerMode::Live,
        Some(TaskStatus::Paused) => ComposerMode::Paused,
        Some(TaskStatus::Stopping) => ComposerMode::Stopping,
        Some(TaskStatus::Draft) => ComposerMode::Draft,
        Some(TaskStatus::Done | TaskStatus::ClosedUnverified) => ComposerMode::Closed,
        Some(TaskStatus::Failed | TaskStatus::Cancelled) => ComposerMode::Ended,
        Some(TaskStatus::Review | TaskStatus::ReadyToMerge) => ComposerMode::Review,
        None => ComposerMode::Unconfirmed,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionModel {
    pub view: Arc<TaskView>,
    pub session: Option<Arc<TaskSession>>,
    pub workers: Vec<Worker>,
    pub active: Vec<Worker>,
    pub finished: Vec<Worker>,
    pub running: Vec<Worker>,
    pub open: Vec<Decision>,
    pub mode: ComposerMode,
}

pub fn session_model(
    index: &WorkspaceIndex,
    state: &StoreSnapshot,
    id: &TaskKey,
) -> Option<SessionModel> {
    let view = index.task(id)?.clone();
    let mode = composer_mode(&view);
    let session = view.task.execution_id.as_ref().and_then(|execution_id| {
        state
            .projects
            .get(&id.project)?
            .session(&ExecutionKey {
                task: id.clone(),
                execution_id: execution_id.clone(),
            })
            .cloned()
    });
    let displayed = session
        .as_deref()
        .map(|session| view.display_session(session));
    let workers = displayed
        .as_ref()
        .map(|s| s.workers.clone())
        .unwrap_or_default();
    let active = workers
        .iter()
        .filter(|w| {
            matches!(
                w.status,
                WorkerStatus::Working
                    | WorkerStatus::WaitingYou
                    | WorkerStatus::Paused
                    | WorkerStatus::Unknown
            )
        })
        .cloned()
        .collect();
    let finished = workers
        .iter()
        .filter(|w| {
            matches!(
                w.status,
                WorkerStatus::Completed | WorkerStatus::Failed | WorkerStatus::Cancelled
            )
        })
        .cloned()
        .collect();
    let running = workers
        .iter()
        .filter(|w| w.status == WorkerStatus::Working && w.waits_for.is_none())
        .cloned()
        .collect();
    let open = if view.task.status == Some(TaskStatus::ClosedUnverified) {
        Vec::new()
    } else {
        displayed
            .iter()
            .flat_map(|s| &s.decisions)
            .filter(|d| decision_open(d))
            .cloned()
            .collect()
    };
    Some(SessionModel {
        view,
        session,
        workers,
        active,
        finished,
        running,
        open,
        mode,
    })
}

impl SessionModel {
    pub fn working_now(&self) -> bool {
        !self.running.is_empty()
            || self.view.task.status == Some(TaskStatus::Working)
                && self.view.resource_wait.is_none()
    }

    pub fn coordinator_line(&self) -> String {
        match self.running.as_slice() {
            [] => "Working…".into(),
            [worker] => format!("Waiting for {}…", worker_label(worker)),
            workers => format!("Waiting for {} workers…", workers.len()),
        }
    }

    pub fn checks(&self) -> Vec<&Check> {
        if let Some(result) = self
            .view
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.result.as_ref())
        {
            return result.checks.iter().collect();
        }
        self.workers
            .iter()
            .rev()
            .filter_map(|worker| worker.result.as_ref())
            .flat_map(|result| &result.checks)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateChip {
    pub fact: Fact,
    pub next: Option<&'static str>,
}

pub fn state_chip(model: &SessionModel, has_git: Option<bool>) -> StateChip {
    let view = &model.view;
    let (label, icon, tone, spin, next) = if view.column == ColumnId::ClosedUnverified
        || view.task.status == Some(TaskStatus::ClosedUnverified)
    {
        (view.fact.text.as_str(), "alert", "st-idle", false, None)
    } else if view.unknown && warning(view, "cancelled_worker_stopping") {
        ("Changing the plan", "loader", "st-warn", true, None)
    } else if view.unknown && view.task.status != Some(TaskStatus::Stopping) {
        (
            if model.mode == ComposerMode::Unconfirmed {
                "Not confirmed"
            } else {
                &view.fact.text
            },
            "alert",
            "st-idle",
            false,
            None,
        )
    } else if let Some(decision) = &view.owner_decision {
        (
            "Needs you",
            if matches!(decision, Decision::Permission(_)) {
                "shield"
            } else {
                "question"
            },
            "st-warn",
            false,
            None,
        )
    } else if owner_integration(view).is_some() {
        (
            "Needs you",
            "merge",
            "st-warn",
            false,
            Some("Confirm integration"),
        )
    } else if let Some(wait) = &view.resource_wait {
        (wait.as_str(), "hourglass", "st-warn", false, None)
    } else if automatic_status_fact(view, None).is_some() {
        let mut fact = view.fact.clone();
        fact.text = in_task(&fact.text).into();
        return StateChip { fact, next: None };
    } else if automatic_recovery(view) {
        (
            "Recovering automatically",
            "hourglass",
            "st-warn",
            false,
            None,
        )
    } else if phase(view) == Some("recovery") && view.task.status == Some(TaskStatus::NeedsYou) {
        (
            if interrupted_turn(view) {
                "Interrupted"
            } else {
                "Stopped"
            },
            "pause",
            "st-warn",
            false,
            Some("Waiting for you"),
        )
    } else {
        match view.task.status {
            Some(TaskStatus::Draft) => ("Not started", "circle", "st-idle", false, None),
            Some(TaskStatus::Paused) => ("Paused", "pause", "st-idle", false, None),
            Some(TaskStatus::Stopping) => ("Stopping", "loader", "st-warn", true, None),
            Some(TaskStatus::Review) => (
                "Review",
                "eye",
                "st-idle",
                false,
                Some(ready_step(&view.task, &view.target, has_git)),
            ),
            Some(TaskStatus::ReadyToMerge) => (
                ready_step(&view.task, &view.target, has_git),
                "check",
                "st-idle",
                false,
                None,
            ),
            Some(TaskStatus::Done) => (
                view.fact.text.as_str(),
                if view.fact.icon.is_empty() {
                    "check-circle"
                } else {
                    view.fact.icon
                },
                "st-idle",
                false,
                None,
            ),
            Some(TaskStatus::Failed) => ("Run failed", "x-circle", "st-bad", false, None),
            Some(TaskStatus::Cancelled) => ("Run cancelled", "x-circle", "st-idle", false, None),
            _ if model.working_now() => (
                "Working",
                "loader",
                "st-run",
                true,
                (!view
                    .sprint
                    .as_ref()
                    .is_some_and(|s| s.run_mode == SprintRunMode::Automatic))
                .then_some("Review"),
            ),
            _ => ("Needs you", "question", "st-warn", false, None),
        }
    };
    StateChip {
        fact: Fact {
            text: in_task(label).into(),
            icon,
            tone,
            spin,
        },
        next,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseState {
    Done,
    Now,
    Todo,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub label: String,
    pub state: PhaseState,
}

pub fn phases(model: &SessionModel, plan_progress: Option<(usize, usize)>) -> Vec<Phase> {
    use PhaseState::*;
    let view = &model.view;
    let status = view.task.status;
    let presentation = view.presentation();
    if status == Some(TaskStatus::ClosedUnverified)
        || presentation.closed_as == Some(ClosedAs::Unconfirmed)
    {
        return Vec::new();
    }
    let entry = |label: &str, state| Phase {
        label: label.into(),
        state,
    };
    if presentation.closed_as == Some(ClosedAs::External)
        || warning(view, "owner_completed_externally")
    {
        return vec![entry("Done outside the app", Done)];
    }
    if let Some(result) = view
        .overlay
        .as_ref()
        .and_then(|overlay| overlay.result.as_ref())
    {
        let conflict = presentation.conflict.filter(|c| *c != ConflictState::None);
        if presentation.closed_as.is_none()
            && (conflict.is_some()
                || matches!(
                    status,
                    Some(TaskStatus::Review | TaskStatus::ReadyToMerge | TaskStatus::Done)
                ))
        {
            let mut rows: Vec<_> = ["Planned", "Executed", "Reviewed", "Verification ran"]
                .into_iter()
                .map(|label| entry(label, Done))
                .collect();
            let result = format!("Result v{}", result.version);
            if status == Some(TaskStatus::Review) {
                rows.push(entry(&result, Now));
            } else {
                let integration = presentation.integration.as_ref();
                let automatic = integration.is_some_and(|i| i.automatic == Some(true));
                let ended = presentation.work == Some(WorkState::Merged)
                    || (status == Some(TaskStatus::Done) && automatic);
                let label = match view.overlay.as_ref().and_then(|o| o.acceptance.as_ref()) {
                    None => result,
                    Some(a) => {
                        let head = if a.automatic == Some(true) {
                            "Automatically accepted"
                        } else {
                            "Accepted"
                        };
                        format!("{head}{}", accepted_version_suffix(a))
                    }
                };
                let held = if !ended && conflict == Some(ConflictState::Resolving) {
                    "Resolving conflict"
                } else {
                    &label
                };
                rows.push(entry(held, if ended { Done } else { Now }));
                let finished = if ended
                    && integration.is_some_and(|i| {
                        i.method == IntegrationMethod::Commit && i.committed != Some(false)
                    }) {
                    "Committed"
                } else if automatic {
                    "Done"
                } else if super::selectors::same_branch(&view.task, &view.target) {
                    "Finished"
                } else {
                    "Merged"
                };
                rows.push(entry(finished, if ended { Done } else { Todo }));
            }
            return rows;
        }
    }
    let count = plan_progress
        .filter(|&(_, total)| total != 0)
        .map(|(done, total)| format!(" {done}/{total}"))
        .unwrap_or_default();
    let executing = format!("Executing{count}");
    if let Some(phase) = phase(view) {
        let at = match phase {
            "not_started" => -1,
            "planning" => 0,
            "execution" => 1,
            "review" => 2,
            "verification" => 3,
            "finalizing" => 4,
            _ => return Vec::new(),
        };
        return [
            if at > 0 { "Planned" } else { "Planning" },
            &executing,
            "Independent review",
            "Verification",
            "Completion",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, label)| {
            entry(
                label,
                match (i as i32).cmp(&at) {
                    std::cmp::Ordering::Less => Done,
                    std::cmp::Ordering::Equal => Now,
                    std::cmp::Ordering::Greater => Todo,
                },
            )
        })
        .collect();
    }
    let started = status.is_some() && status != Some(TaskStatus::Draft);
    let late = matches!(
        status,
        Some(TaskStatus::Review | TaskStatus::ReadyToMerge | TaskStatus::Done)
    );
    let executing = match status {
        Some(TaskStatus::Paused | TaskStatus::Stopping) => {
            format!("{} at {executing}", status_word(status))
        }
        _ => executing,
    };
    vec![
        entry("Planned", if started { Done } else { Now }),
        entry(
            &executing,
            if late {
                Done
            } else if started {
                Now
            } else {
                Todo
            },
        ),
        entry("Independent review", if late { Done } else { Todo }),
        entry("Verification", if late { Done } else { Todo }),
        entry(
            "Completion",
            if status == Some(TaskStatus::Done) {
                Done
            } else if late {
                Now
            } else {
                Todo
            },
        ),
    ]
}

/// The caller must pass just the confirmed runtime checks. Worker
/// assertions alone cannot make verification read as passed.
pub fn verification_face(running: bool, follows_review: bool, checks: &[Check]) -> WorkerFace {
    if running {
        return face("Running", "st-run", "loader", true);
    }
    let failed = checks
        .iter()
        .filter(|c| c.outcome == CheckOutcome::Failed)
        .count();
    if failed > 0 {
        return face(format!("{failed} failed"), "st-bad", "x-circle", false);
    }
    if !checks.is_empty() {
        if checks.iter().all(|c| c.outcome == CheckOutcome::Passed) {
            return face(
                format!("{} passed", checks.len()),
                "st-ok",
                "check-circle",
                false,
            );
        }
        return face("Not all confirmed", "st-warn", "help", false);
    }
    if !follows_review {
        return face("Verification will not run", "st-warn", "alert", false);
    }
    face("Not run", "st-idle", "circle", false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnconfirmedKind {
    Stopping,
    ExitUnconfirmed,
    Records,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconfirmedState {
    pub kind: UnconfirmedKind,
    pub closable: bool,
}

pub fn unconfirmed_state(m: &SessionModel) -> Option<UnconfirmedState> {
    if m.mode != ComposerMode::Unconfirmed {
        return None;
    }
    let view = &m.view;
    if warning(view, "process_exit_pending") {
        return Some(UnconfirmedState {
            kind: UnconfirmedKind::Stopping,
            closable: true,
        });
    }
    if warning(view, "process_exit_unconfirmed") {
        return Some(UnconfirmedState {
            kind: UnconfirmedKind::ExitUnconfirmed,
            closable: true,
        });
    }
    Some(UnconfirmedState {
        kind: UnconfirmedKind::Records,
        closable: view.task.execution_id.is_some()
            && view.task.source_version.is_some()
            && warning(view, "contradictory_evidence"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeKind {
    Paused,
    Held,
    Automatic,
    Evidence,
    Final,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeAction {
    ContinueTask,
    RetryTask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub kind: ResumeKind,
    pub action: Option<ResumeAction>,
    pub text: &'static str,
    pub why: String,
}

pub fn resume_state(view: &TaskView) -> Option<ResumeState> {
    use ResumeKind::*;
    let mode = composer_mode(view);
    let state = |kind, action, text, why: &str| {
        Some(ResumeState {
            kind,
            action,
            text,
            why: why.into(),
        })
    };
    if mode == ComposerMode::Archived {
        return None;
    }
    if mode == ComposerMode::Offline {
        return state(Unknown, None, "Machine disconnected", NOT_CONFIRMED);
    }
    if warning(view, "external_close_waiting_for_exit") {
        return state(
            Evidence,
            None,
            "Waiting for exit evidence",
            "Wait for the runtime to confirm the process exit.",
        );
    }
    if mode == ComposerMode::Stopping {
        return state(
            Evidence,
            None,
            "Stopping",
            "Available once every worker is confirmed as stopped",
        );
    }
    if warning(view, "process_exit_unconfirmed") {
        return state(Evidence, None, "Waiting for exit evidence", "A process of this task did not confirm that it stopped. Nothing can resume or continue while that is unknown; the service checks it again the next time it starts.");
    }
    if warning(view, "process_exit_pending") || warning(view, "cancelled_worker_stopping") {
        return state(Evidence, None, "Waiting for processes to stop", "The service is confirming that this task's processes stopped and then continues by itself. Nothing can resume or continue until then.");
    }
    if mode == ComposerMode::Unconfirmed {
        return state(Unknown, None, "Not confirmed", NOT_CONFIRMED);
    }
    match view.task.status {
        Some(TaskStatus::Done | TaskStatus::ClosedUnverified) => state(Final, None, "Closed", "This task is closed. Rework is not available."),
        Some(TaskStatus::Cancelled) => state(Final, None, "Run cancelled",
            "This run was cancelled. A cancelled run is final and cannot be resumed; Close task moves it to Done and keeps what was done."),
        Some(TaskStatus::Failed) => state(Final, None, "Run failed",
            "This run failed and cannot be resumed. Close task moves it to Done and keeps what was done."),
        Some(TaskStatus::Paused) if automatic_pause(view).is_some() => state(Automatic, None, "Paused by Automatic",
            "Automatic paused this task and continues it by itself once the cause is resolved. Nothing is replayed. Write a message to steer it; what you can do is on the card above the message box."),
        Some(TaskStatus::Paused) => state(Paused, Some(ResumeAction::ContinueTask), "Paused by you", ""),
        _ if mode == ComposerMode::Automatic => state(Automatic, None, "Recovering automatically",
            "The service continues this task from its recorded state by itself. Nothing is needed from you, and nothing is replayed."),
        Some(TaskStatus::NeedsYou) if phase(view) == Some("recovery") => {
            if view.saved.as_ref().and_then(|saved| saved.conflict.as_deref()).is_some_and(|c| c != "none") {
                state(Held, None, "Conflict", "A merge is in progress. Resolve or abort it first")
            } else {
                state(Held, Some(ResumeAction::RetryTask), if interrupted_turn(view) { "Interrupted" } else { "Stopped" }, "")
            }
        }
        _ => None,
    }
}

fn interrupted_turn(view: &TaskView) -> bool {
    let why = view
        .task
        .projection
        .as_ref()
        .and_then(|p| p.wait_reason.as_deref())
        .unwrap_or_default()
        .trim();
    matches!(why, "" | "turn_interrupted" | "native_recovery_failed")
        || why.ends_with("_outcome_unknown")
        || why.ends_with("_unconfirmed")
}

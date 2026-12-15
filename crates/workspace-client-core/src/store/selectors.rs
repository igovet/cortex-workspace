use super::store::{PlanningFacts, ProjectSnapshot, StoreSnapshot, TaskCardFacts};
use crate::{
    diff::{ChangeSet, KeyedRows},
    model::*,
    views::{
        archive::closed_as_is,
        review::accepted_version_suffix,
        sprint::automatic_queue,
        sprint_blockers::{deliverable_wait_text, sprint_output_wait},
        status_text::{plain_phase, plain_reason, plain_stop, resource_wait_label},
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnId {
    Needs,
    Todo,
    Work,
    Review,
    Merge,
    Done,
    ClosedUnverified,
    Archive,
}

impl ColumnId {
    pub fn id(self) -> &'static str {
        match self {
            Self::Needs => "needs",
            Self::Todo => "todo",
            Self::Work => "work",
            Self::Review => "review",
            Self::Merge => "merge",
            Self::Done => "done",
            Self::ClosedUnverified => "closed_unverified",
            Self::Archive => "archive",
        }
    }

    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::ClosedUnverified)
    }
}

pub const COLUMNS: [(ColumnId, &str, &str, &str); 7] = [
    (ColumnId::Needs, "Needs you", "question", "st-warn"),
    (ColumnId::Todo, "Not started", "circle", ""),
    (ColumnId::Work, "Working", "loader", "st-run"),
    (ColumnId::Review, "Review", "eye", "st-warn"),
    (ColumnId::Merge, "Ready to merge", "merge", "st-ok"),
    (ColumnId::Done, "Done", "check-circle", ""),
    (
        ColumnId::ClosedUnverified,
        "Closed, not verified",
        "alert",
        "",
    ),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fact {
    pub text: String,
    pub tone: &'static str,
    pub icon: &'static str,
    pub spin: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    pub key: TaskKey,
    pub task: Arc<Task>,
    pub project: Arc<Project>,
    pub machine: Option<Arc<Machine>>,
    pub sprint: Option<Arc<Sprint>>,
    pub overlay: Option<Arc<TaskOverlay>>,
    pub saved: Option<TaskCardFacts>,
    pub has_git: Option<bool>,
    pub column: ColumnId,
    pub unknown: bool,
    pub fact: Fact,
    pub at: Option<i64>,
    pub target: String,
    pub running: usize,
    pub resource_wait: Option<String>,
    pub owner_decision: Option<Decision>,
    pub owner_hold: Option<OwnerHold>,
}

impl TaskView {
    /// A running node may still be waiting for its worker session to bind.
    /// Only a generic activity warning can be displaced by roster evidence.
    pub fn worker_admission_pending(&self) -> bool {
        self.task.status == Some(TaskStatus::Working)
            && warning(self, "execution_activity_unconfirmed")
            && warning(self, "activity_waiting_for_worker_session")
    }

    /// Apply the board's lifecycle fences without changing the saved roster.
    pub fn display_session<'a>(
        &self,
        session: &'a TaskSession,
    ) -> std::borrow::Cow<'a, TaskSession> {
        let visible =
            !self.unknown && !matches!(self.column, ColumnId::Archive | ColumnId::ClosedUnverified);
        let live = visible
            && matches!(
                self.task.status,
                Some(TaskStatus::Working | TaskStatus::NeedsYou)
            );
        let workers_live = live || (visible && self.task.status == Some(TaskStatus::Stopping));
        let authoring = warning(self, "owner_question_authoring_pending");
        let admission = self.worker_admission_pending();
        let mut shown = std::borrow::Cow::Borrowed(session);
        if !live || authoring || admission {
            let filtered = shown.to_mut();
            filtered.decisions.retain(|d| {
                !decision_open(d)
                    || live
                        && !(authoring
                            && matches!(d, Decision::Question(q) if q.worker_id.is_none()))
            });
            for worker in &mut filtered.workers {
                if (!workers_live || admission) && worker.status == WorkerStatus::Working
                    || !workers_live && worker.status == WorkerStatus::WaitingYou
                {
                    worker.status = WorkerStatus::Unknown;
                    worker.now = None;
                    worker.waits_for = None;
                }
            }
        }
        shown
    }

    pub fn offline(&self) -> bool {
        self.machine
            .as_ref()
            .is_none_or(|m| m.connection.state != ConnectionState::Connected)
    }

    pub(crate) fn dependency_owner_input(&self) -> bool {
        self.task.projection.as_ref().is_some_and(|projection| {
            projection
                .orchestration_waits
                .iter()
                .any(|wait| wait.reason == "dependency_handoff_owner_input")
        })
    }

    pub(crate) fn runtime_activity_wait(&self) -> Option<&'static str> {
        if self.task.status != Some(TaskStatus::Working)
            // The warning is a conservative fallback for a missing runtime
            // receipt.  A current execution session is stronger evidence: if
            // it already contains a runnable worker, do not hide that worker
            // behind a stale warning (this also covers history-only task
            // deltas, which may refresh the warning without replacing the
            // session roster).
            || self.running > 0
            || !warning(self, "execution_activity_unconfirmed")
        {
            return None;
        }
        Some(if warning(self, "activity_waiting_for_worker_session") {
            "Waiting for the runtime to start the worker session"
        } else if warning(self, "activity_waiting_for_coordinator_turn") {
            "Waiting for the runtime to start the coordinator's next turn"
        } else {
            "Waiting for runtime activity"
        })
    }

    pub(crate) fn checkout_wait_work_continues(&self) -> Option<bool> {
        let projection = self.task.projection.as_ref()?;
        if !projection
            .warnings
            .iter()
            .any(|w| matches!(w.as_str(), "waiting_for_files" | "waiting_for_sprint_turn"))
        {
            return None;
        }
        Some(
            projection
                .checkout_wait_work_continues()
                .unwrap_or(self.running > 0),
        )
    }

    pub fn checkout(&self) -> Option<&Checkout> {
        self.overlay
            .as_ref()
            .and_then(|row| row.checkout.as_ref())
            .or(self.task.checkout.as_ref())
    }

    pub fn presentation(&self) -> &TaskPresentation {
        self.overlay
            .as_ref()
            .map_or(&self.task.presentation, |row| &row.presentation)
    }

    pub fn process(&self) -> Option<ProcessState> {
        let facts = self.presentation();
        if facts
            .archive
            .as_ref()
            .is_some_and(|archive| archive.stop_unconfirmed == Some(true))
        {
            return Some(ProcessState::Unknown);
        }
        facts.process.or_else(|| {
            let native = super::wire::projection_status(self.task.projection.as_ref()?);
            Some(match native {
                None | Some(TaskStatus::ClosedUnverified) => ProcessState::Unknown,
                Some(TaskStatus::Working | TaskStatus::NeedsYou) => ProcessState::Live,
                Some(_) => ProcessState::Stopped,
            })
        })
    }

    pub fn stale_result(&self) -> bool {
        let Some(overlay) = self.overlay.as_ref() else {
            return false;
        };
        let Some(result) = overlay.result.as_ref() else {
            return false;
        };
        if overlay.review.as_ref().is_some_and(|review| {
            review.pending == Some(true) && review.unblock_action == Some(ReviewUnblockAction::Wait)
        }) {
            return false;
        }
        result_digest_changed(self, result)
            || result
                .warnings
                .as_ref()
                .is_some_and(|w| w.iter().any(|w| w == "workspace_drift"))
    }

    pub fn dependency_ready(&self, mode: Option<SprintRunMode>) -> bool {
        dependency_ready(&self.task, self.overlay.as_deref(), mode)
    }

    pub fn title(&self) -> &str {
        task_title(&self.task).unwrap_or("Untitled task")
    }
}

fn dependency_ready(
    task: &Task,
    overlay: Option<&TaskOverlay>,
    mode: Option<SprintRunMode>,
) -> bool {
    let facts = overlay.map_or(&task.presentation, |row| &row.presentation);
    if matches!(
        facts.closed_as,
        Some(ClosedAs::Cancel | ClosedAs::Unconfirmed)
    ) {
        return false;
    }
    let status = task.status;
    if mode == Some(SprintRunMode::Automatic) {
        return status == Some(TaskStatus::Done);
    }
    if facts.work == Some(WorkState::Merged)
        || (status == Some(TaskStatus::Done)
            && matches!(facts.closed_as, Some(ClosedAs::External | ClosedAs::AsIs)))
    {
        return true;
    }
    let Some(overlay) = overlay else {
        return false;
    };
    let Some(result) = overlay.result.as_ref() else {
        return false;
    };
    status == Some(TaskStatus::ReadyToMerge)
        && facts.conflict == Some(ConflictState::None)
        && facts.workspace_digest.as_deref() == Some(&result.digest)
        && (overlay
            .acceptance
            .as_ref()
            .is_some_and(|a| a.digest == result.digest)
            || (result.automatic_ready == Some(true)
                && !result.checks.is_empty()
                && result
                    .checks
                    .iter()
                    .all(|c| c.outcome == CheckOutcome::Passed && c.running != Some(true))))
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSummary {
    pub project: Arc<Project>,
    pub machine: Option<Arc<Machine>>,
    pub offline: bool,
    pub confirmed: bool,
    pub status: Option<Arc<ProjectStatus>>,
    pub views: Vec<Arc<TaskView>>,
    pub counts: BTreeMap<ColumnId, usize>,
    pub sprints: Vec<Arc<Sprint>>,
    pub planning_facts: BTreeMap<SprintId, PlanningFacts>,
    pub archived: usize,
    pub worktrees: usize,
    pub at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerHold {
    pub code: String,
    pub reason: String,
    pub needs_owner: bool,
}

#[derive(Default)]
pub struct WorkspaceIndex {
    pub views: KeyedRows<TaskKey, TaskView>,
    pub planning: KeyedRows<TaskKey, TaskView>,
    pub archive: KeyedRows<TaskKey, TaskView>,
    pub summaries: KeyedRows<ProjectKey, ProjectSummary>,
    pub orders: BTreeMap<SprintKey, SprintOrder>,
}

#[derive(Default)]
pub struct IndexChanges {
    pub views: ChangeSet<TaskKey, TaskView>,
    pub planning: ChangeSet<TaskKey, TaskView>,
    pub archive: ChangeSet<TaskKey, TaskView>,
    pub summaries: ChangeSet<ProjectKey, ProjectSummary>,
}

impl WorkspaceIndex {
    pub fn task(&self, key: &TaskKey) -> Option<&Arc<TaskView>> {
        self.views
            .get(key)
            .or_else(|| self.planning.get(key))
            .or_else(|| self.archive.get(key))
    }

    /// Reconcile visible rows and summaries without making text-only history
    /// part of a board row's equality.
    pub fn reconcile(&mut self, snapshot: &StoreSnapshot) -> IndexChanges {
        let mut views = Vec::new();
        let mut planning = Vec::new();
        let mut archive = Vec::new();
        let mut orders = BTreeMap::new();
        for (key, rows) in &snapshot.projects {
            let Some(project) = &rows.project else {
                continue;
            };
            let machine = snapshot.machines.get(&key.machine_id);
            let offline = machine.is_none_or(|m| m.connection.state != ConnectionState::Connected);
            let planning_ids: BTreeSet<_> = rows
                .sprints
                .rows()
                .iter()
                .filter_map(|(_, s)| s.planning_task_id.as_ref())
                .collect();
            let mut memberships = BTreeMap::new();
            let mut held_tasks = BTreeSet::new();
            for (id, sprint) in rows.sprints.rows() {
                if sprint.archived_at.is_none() {
                    for member in &sprint.task_ids {
                        memberships.entry(member).or_insert(sprint);
                    }
                }
                if let Some(graph) = rows.graphs.get(id).and_then(|state| state.confirmed()) {
                    if sprint.archived_at.is_none() {
                        held_tasks.extend(revision_held(graph));
                    }
                    if graph.order.mode == sprint.run_mode
                        && graph.order.queue_state == sprint.queue_state
                    {
                        orders.insert(
                            SprintKey {
                                project: key.clone(),
                                sprint_id: id.clone(),
                            },
                            graph.order.clone(),
                        );
                    }
                }
            }
            for (id, task) in rows.tasks.rows() {
                let key = TaskKey {
                    project: key.clone(),
                    task_id: id.clone(),
                };
                let session = task.execution_id.as_ref().and_then(|id| {
                    rows.session(&ExecutionKey {
                        task: key.clone(),
                        execution_id: id.clone(),
                    })
                });
                let authoring = task.projection.as_ref().is_some_and(|p| {
                    p.warnings
                        .iter()
                        .any(|w| w == "owner_question_authoring_pending")
                });
                let decision = session
                    .filter(|_| {
                        matches!(
                            task.status,
                            Some(TaskStatus::Working | TaskStatus::NeedsYou)
                        )
                    })
                    .and_then(|session| {
                        session.decisions.iter().find(|d| {
                            decision_open(d)
                                && !(authoring
                                    && matches!(d, Decision::Question(q) if q.worker_id.is_none()))
                        })
                    })
                    .cloned();
                let sprint = task
                    .sprint_id
                    .as_ref()
                    .and_then(|id| rows.sprints.get(id))
                    .or_else(|| memberships.get(id).copied())
                    .filter(|sprint| sprint.archived_at.is_none());
                let archived = rows.is_archived(id);
                let overlay = rows.overlays.get(id);
                let presentation = overlay.map_or(&task.presentation, |row| &row.presentation);
                let closed_unverified = task.status == Some(TaskStatus::ClosedUnverified)
                    || presentation.closed_as == Some(ClosedAs::Unconfirmed);
                let unconfirmed = !archived
                    && !closed_unverified
                    && (offline
                        || task.status.is_none()
                        || presentation.process == Some(ProcessState::Unknown)
                        || project.issue.is_some()
                        || rows
                            .project_status()
                            .is_some_and(|status| status.has_issue())
                        || project.activated == Some(false));
                let target = overlay
                    .and_then(|row| row.target_branch.as_ref())
                    .or(task.target_branch.as_ref())
                    .or_else(|| sprint.and_then(|s| s.target_branch.as_ref()))
                    .or(project.default_branch.as_ref())
                    .cloned()
                    .unwrap_or_default();
                let queue_hold = sprint
                    .and_then(|s| automatic_queue(s))
                    .filter(|hold| hold.task_id.as_ref() == Some(id));
                let owner_hold = queue_hold.filter(|_| !authoring).map(|hold| OwnerHold {
                    code: hold.code.clone(),
                    reason: hold.reason.clone(),
                    needs_owner: hold.needs_owner,
                });
                let saved = rows.card_facts(id);
                let conflict = presentation
                    .conflict
                    .filter(|conflict| *conflict != ConflictState::None);
                let column = if archived {
                    ColumnId::Archive
                } else if closed_unverified {
                    ColumnId::ClosedUnverified
                } else if !unconfirmed
                    && task.status == Some(TaskStatus::ReadyToMerge)
                    && queue_hold.is_some_and(|hold| hold.kind == QueueHoldKind::OwnerIntegration)
                {
                    ColumnId::Merge
                } else if !unconfirmed
                    && (conflict.is_some()
                        || decision.is_some()
                        || owner_hold.as_ref().is_some_and(|h| h.needs_owner))
                    && !matches!(
                        task.status,
                        Some(TaskStatus::Done | TaskStatus::ClosedUnverified)
                    )
                {
                    ColumnId::Needs
                } else {
                    column_of(task.status, task.execution_id.is_some())
                };
                let running = session.map_or(0, |session| {
                    session
                        .workers
                        .iter()
                        .filter(|w| w.status == WorkerStatus::Working && w.waits_for.is_none())
                        .count()
                });
                let order = sprint.and_then(|sprint| {
                    orders.get(&SprintKey {
                        project: key.project.clone(),
                        sprint_id: sprint.id.clone(),
                    })
                });
                let pending =
                    order.and_then(|order| order.not_started.iter().find(|row| row.task_id == *id));
                let held = held_tasks.contains(id);
                let at = task
                    .projection
                    .as_ref()
                    .and_then(|row| row.last_confirmed_at.as_deref())
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                    .map(|date| date.timestamp_millis());
                let mut view = TaskView {
                    key: key.clone(),
                    task: task.clone(),
                    project: project.clone(),
                    machine: machine.cloned(),
                    sprint: sprint.cloned(),
                    overlay: overlay.cloned(),
                    saved: saved.cloned(),
                    has_git: rows.has_git(),
                    column,
                    unknown: unconfirmed,
                    fact: Fact::default(),
                    at,
                    target,
                    running,
                    resource_wait: None,
                    owner_decision: decision.filter(|_| {
                        !unconfirmed
                            && !archived
                            && !closed_unverified
                            && matches!(
                                task.status,
                                Some(TaskStatus::Working | TaskStatus::NeedsYou)
                            )
                    }),
                    owner_hold,
                };
                // A worker read can outlive the task's active phase, even
                // when the board retains the same execution id.
                if unconfirmed
                    || archived
                    || closed_unverified
                    || view.worker_admission_pending()
                    || rows.status == super::StoreStatus::Stale
                    || !matches!(
                        task.status,
                        Some(TaskStatus::Working | TaskStatus::NeedsYou | TaskStatus::Stopping)
                    )
                    || matches!(
                        view.process(),
                        Some(ProcessState::Stopped | ProcessState::Unknown)
                    )
                {
                    view.running = 0;
                }
                view.resource_wait = wait_fact(&view, rows);
                view.fact = task_fact(&view, rows, pending, held);
                if task.planning_sprint_id.is_some() || planning_ids.contains(id) {
                    planning.push((key, view));
                } else if archived {
                    archive.push((key, view));
                } else {
                    views.push((key, view));
                }
            }
        }
        let changes = IndexChanges {
            views: self
                .views
                .reconcile(views)
                .expect("scoped unique task rows"),
            planning: self
                .planning
                .reconcile(planning)
                .expect("scoped unique planning rows"),
            archive: self
                .archive
                .reconcile(archive)
                .expect("scoped unique archive rows"),
            ..Default::default()
        };
        self.orders = orders;
        let mut by_project: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (key, view) in self.views.rows() {
            by_project
                .entry(&key.project)
                .or_default()
                .push(view.clone());
        }
        let mut archived = BTreeMap::<_, usize>::new();
        for (key, _) in self.archive.rows() {
            *archived.entry(&key.project).or_default() += 1;
        }
        let summaries = snapshot.projects.iter().filter_map(|(key, rows)| {
            let project = rows.project.as_ref()?.clone();
            let machine = snapshot.machines.get(&key.machine_id).cloned();
            let offline = machine
                .as_ref()
                .is_none_or(|m| m.connection.state != ConnectionState::Connected);
            let views = by_project.remove(key).unwrap_or_default();
            let mut counts = COLUMNS
                .iter()
                .map(|&(column, _, _, _)| (column, 0))
                .collect::<BTreeMap<_, _>>();
            for view in &views {
                *counts.entry(view.column).or_default() += 1;
            }
            let worktrees = views
                .iter()
                .filter(|view| matches!(view.task.checkout, Some(Checkout::Worktree { .. })))
                .count();
            let at = views.iter().filter_map(|view| view.at).max();
            let sprints = rows
                .sprints
                .rows()
                .iter()
                .filter(|(id, s)| {
                    s.archived_at.is_none()
                        || rows
                            .planning_facts(id)
                            .is_some_and(|facts| facts.deletion_pending)
                })
                .map(|(_, s)| s.clone())
                .collect::<Vec<_>>();
            let planning_facts = sprints
                .iter()
                .filter_map(|s| Some((s.id.clone(), rows.planning_facts(&s.id)?.clone())))
                .collect();
            Some((
                key.clone(),
                ProjectSummary {
                    project,
                    machine,
                    offline,
                    confirmed: rows.confirmed(),
                    status: rows.project_status().cloned(),
                    views,
                    counts,
                    sprints,
                    planning_facts,
                    worktrees,
                    archived: archived.get(key).copied().unwrap_or(0),
                    at,
                },
            ))
        });
        IndexChanges {
            summaries: self
                .summaries
                .reconcile(summaries)
                .expect("scoped unique summaries"),
            ..changes
        }
    }

    pub fn project_columns<'a>(
        &self,
        summary: &'a ProjectSummary,
    ) -> BTreeMap<ColumnId, Vec<&'a Arc<TaskView>>> {
        let mut result = BTreeMap::<_, Vec<_>>::new();
        for view in &summary.views {
            result.entry(view.column).or_default().push(view);
        }
        for (&column, rows) in &mut result {
            let mut slots: BTreeMap<SprintId, Vec<usize>> = BTreeMap::new();
            for (index, row) in rows.iter().enumerate() {
                if let Some(sprint) = &row.sprint {
                    slots.entry(sprint.id.clone()).or_default().push(index);
                }
            }
            for (sprint_id, slots) in slots {
                let key = SprintKey {
                    project: rows[slots[0]].key.project.clone(),
                    sprint_id,
                };
                let Some(order) = self.orders.get(&key) else {
                    continue;
                };
                let mut members: Vec<_> = slots.iter().map(|&index| rows[index]).collect();
                match column {
                    ColumnId::Work => members.sort_by_cached_key(|view| {
                        order
                            .working
                            .iter()
                            .position(|row| row.task_id == view.key.task_id)
                            .unwrap_or(usize::MAX)
                    }),
                    ColumnId::Todo => members.sort_by_cached_key(|view| {
                        order
                            .not_started
                            .iter()
                            .find(|row| row.task_id == view.key.task_id)
                            .and_then(|row| row.rank)
                            .unwrap_or(u64::MAX)
                    }),
                    _ => {}
                }
                for (index, row) in slots.into_iter().zip(members) {
                    rows[index] = row;
                }
            }
        }
        result
    }
}

/// A later answer settles a saved question, even with notes after the answer.
pub fn open_planning_entry(sprint: &Sprint) -> Option<&SprintEntry> {
    sprint
        .conversation
        .as_ref()?
        .iter()
        .rev()
        .find(|entry| {
            matches!(
                entry.kind,
                SprintEntryKind::Question | SprintEntryKind::Answer
            )
        })
        .filter(|entry| entry.kind == SprintEntryKind::Question)
}

/// Bind a checkout used by Git and Code to the task's own recorded location.
pub fn task_checkout<'a>(
    repo: &'a ProjectRepository,
    task: &Task,
) -> Option<&'a RepositoryCheckout> {
    if repo.project_id != task.project_id {
        return None;
    }
    bound_checkout(repo, &task.id, task.checkout.as_ref()?)
}

fn bound_checkout<'a>(
    repo: &'a ProjectRepository,
    task_id: &TaskId,
    binding: &Checkout,
) -> Option<&'a RepositoryCheckout> {
    match binding {
        Checkout::Main { .. } => repo.checkouts.iter().find(|c| c.kind == CheckoutKind::Main),
        Checkout::Worktree {
            id, unavailable, ..
        } if *unavailable != Some(true) => repo.checkouts.iter().find(|c| {
            c.kind == CheckoutKind::Worktree
                && id
                    .as_ref()
                    .map_or(c.task_id.as_ref() == Some(task_id), |id| &c.id == id)
        }),
        _ => None,
    }
}

/// Prefer the service's comparison. A fallback is explicitly checkout data;
/// a closed task in a shared folder must never inherit someone else's edits.
pub fn task_changes(project: &super::ProjectSnapshot, task_id: &TaskId) -> Option<TaskChanges> {
    let task = project.tasks.get(task_id)?;
    task.execution_id.as_ref()?;
    let overlay = project.overlays.get(task_id);
    let comments = overlay.and_then(|o| o.comments.clone());
    let saved = overlay.map_or(&task.presentation, |row| &row.presentation);
    let repo = project.repository_details();
    let recorded = repo.and_then(|r| r.task_diffs.as_ref()?.get(task_id));
    let closed = task.status == Some(TaskStatus::Done);
    let own = overlay.and_then(|o| o.recorded_edit_paths.as_ref());
    if closed
        && (saved.closed_as != Some(ClosedAs::AsIs)
            || (recorded.is_none() && own.is_none_or(|paths| paths.is_empty())))
    {
        return None;
    }
    let unavailable_reason =
        recorded
            .and_then(|d| d.reason.clone())
            .or_else(|| match project.repository.as_deref() {
                Some(ReadState::Refused { reason, .. }) => Some(reason.clone()),
                _ => None,
            });
    let (source, files) = if let Some(recorded) = recorded {
        (
            Some(TaskChangesSource::Recorded),
            Some(recorded.files.clone()),
        )
    } else if let Some(checkout) = repo.and_then(|r| {
        let binding = overlay
            .and_then(|row| row.checkout.as_ref())
            .or(task.checkout.as_ref())?;
        bound_checkout(r, task_id, binding)
    }) {
        let mut files: Vec<FileDiff> = Vec::new();
        let mut indices = std::collections::HashMap::new();
        for file in &checkout.files {
            if closed
                && checkout.kind == CheckoutKind::Main
                && own.is_none_or(|paths| !paths.contains(&file.diff.path))
            {
                continue;
            }
            let at = *indices.entry(&file.diff.path).or_insert(files.len());
            if let Some(known) = files.get_mut(at) {
                known.add = known.add.saturating_add(file.diff.add);
                known.del = known.del.saturating_add(file.diff.del);
                known.hunks.extend(file.diff.hunks.iter().cloned());
            } else {
                files.push(file.diff.clone());
            }
        }
        (Some(TaskChangesSource::Checkout), Some(files))
    } else {
        (None, None)
    };
    Some(TaskChanges {
        task_id: task_id.clone(),
        source,
        files,
        unavailable_reason,
        comments,
    })
}

pub fn decision_open(decision: &Decision) -> bool {
    match decision {
        Decision::Question(q) => {
            q.answer.is_none()
                && !q.withdrawn
                && q.suspended != Some(true)
                && q.replaced_by.is_none()
        }
        Decision::Permission(p) => !p.withdrawn,
    }
}

pub fn decision_identity(decision: &Decision) -> &str {
    match decision {
        Decision::Question(q) => q.id.as_str(),
        Decision::Permission(p) => &p.id,
    }
}

pub fn awaits_owner(view: &TaskView) -> bool {
    !view.unknown
        && matches!(
            view.column,
            ColumnId::Needs | ColumnId::Review | ColumnId::Merge
        )
}

pub fn column_of(status: Option<TaskStatus>, started: bool) -> ColumnId {
    match status {
        Some(TaskStatus::Draft) => ColumnId::Todo,
        Some(TaskStatus::Working | TaskStatus::Stopping) => ColumnId::Work,
        Some(
            TaskStatus::NeedsYou | TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Cancelled,
        ) => ColumnId::Needs,
        Some(TaskStatus::Review) => ColumnId::Review,
        Some(TaskStatus::ReadyToMerge) => ColumnId::Merge,
        Some(TaskStatus::Done) => ColumnId::Done,
        Some(TaskStatus::ClosedUnverified) => ColumnId::ClosedUnverified,
        None if started => ColumnId::Work,
        None => ColumnId::Todo,
    }
}

pub fn same_branch(task: &Task, target: &str) -> bool {
    !target.is_empty()
        && match &task.checkout {
            Some(Checkout::Main { branch } | Checkout::Worktree { branch, .. }) => branch == target,
            None => false,
        }
}

pub fn ready_step(task: &Task, target: &str, has_git: Option<bool>) -> &'static str {
    if has_git == Some(false)
        || same_branch(task, target)
        || target.is_empty() && matches!(task.checkout, Some(Checkout::Main { .. }))
    {
        "Ready to finish"
    } else {
        "Ready to merge"
    }
}

pub fn ready_label(task: &Task, overlay: Option<&TaskOverlay>, target: &str) -> String {
    let git = overlay.and_then(|overlay| overlay.git.as_ref());
    if git.is_some_and(|g| g.already_in_target && g.target_branch == target) {
        return format!("Already in {target}");
    }
    if git.is_some_and(|g| g.no_changes == Some(true) && g.commit_available != Some(true)) {
        return "Nothing to commit".into();
    }
    if same_branch(task, target) {
        return if git.is_some_and(|g| g.commit_available == Some(true)) {
            format!("Commit to {target}")
        } else {
            "Review task".into()
        };
    }
    ready_step(task, target, None).into()
}

fn ordinal(n: u64) -> String {
    format!(
        "{n}{}",
        if matches!(n % 100, 11..=13) {
            "th"
        } else {
            match n % 10 {
                1 => "st",
                2 => "nd",
                3 => "rd",
                _ => "th",
            }
        }
    )
}

pub fn status_word(status: Option<TaskStatus>) -> &'static str {
    match status {
        Some(TaskStatus::Draft) => "Not started",
        Some(TaskStatus::Working) => "Working",
        Some(TaskStatus::NeedsYou) => "Needs you",
        Some(TaskStatus::Stopping) => "Stopping",
        Some(TaskStatus::Paused) => "Paused",
        Some(TaskStatus::Review) => "Review",
        Some(TaskStatus::ReadyToMerge) => "Ready to merge",
        Some(TaskStatus::Done) => "Done",
        Some(TaskStatus::ClosedUnverified) => "Closed, not verified",
        Some(TaskStatus::Failed) => "Run failed",
        Some(TaskStatus::Cancelled) => "Run cancelled",
        None => "Not confirmed",
    }
}

fn fact(text: impl Into<String>, tone: &'static str, icon: &'static str) -> Fact {
    Fact {
        text: text.into(),
        tone,
        icon,
        spin: false,
    }
}

fn working_fact(text: impl Into<String>) -> Fact {
    Fact {
        spin: true,
        ..fact(text, "st-run", "loader")
    }
}

fn task_title(task: &Task) -> Option<&str> {
    task.title.as_deref().or_else(|| {
        task.description
            .as_deref()
            .or(task.description_preview.as_deref())
            .and_then(|d| d.lines().find(|line| !line.trim().is_empty()))
            .map(str::trim)
    })
}

fn issue(view: &TaskView) -> Option<&str> {
    view.saved
        .as_ref()
        .and_then(|saved| saved.issue.as_deref())
        .or_else(|| view.task.projection.as_ref()?.wait_reason.as_deref())
}

fn warning(view: &TaskView, code: &str) -> bool {
    view.task
        .projection
        .as_ref()
        .is_some_and(|p| p.warnings.iter().any(|w| w == code))
}

fn observed_phase(view: &TaskView) -> Option<&str> {
    let saved_status = view
        .overlay
        .as_ref()
        .and_then(|row| row.status)
        .or_else(|| view.saved.as_ref()?.status);
    if saved_status.is_some() && saved_status == view.task.status {
        return None;
    }
    let projection = view.task.projection.as_ref()?;
    let runtime_status = super::wire::projection_status(projection)?;
    // The product record replaced the runtime's status (a reviewed task recorded as
    // done): its phase is no longer current (port.ts `overlayTask`). A reopened or
    // durably closed task keeps the runtime's status, and so its phase.
    if view.task.status.is_some() && view.task.status != Some(runtime_status) {
        return None;
    }
    (projection.phase != "not_started").then_some(projection.phase.as_str())
}

fn task_queue_hold(view: &TaskView) -> Option<&SprintQueue> {
    automatic_queue(view.sprint.as_deref()?)
        .filter(|hold| hold.task_id.as_ref() == Some(&view.key.task_id))
}

pub(super) fn owner_integration(view: &TaskView) -> Option<&SprintQueue> {
    if view.unknown
        || view.column == ColumnId::Archive
        || view.task.status != Some(TaskStatus::ReadyToMerge)
    {
        return None;
    }
    task_queue_hold(view).filter(|hold| hold.kind == QueueHoldKind::OwnerIntegration)
}

pub(super) fn automatic_status_fact(
    view: &TaskView,
    board_acceptance: Option<&Acceptance>,
) -> Option<Fact> {
    use TaskStatus::*;
    if view.unknown
        || matches!(view.column, ColumnId::Archive | ColumnId::ClosedUnverified)
        || matches!(view.task.status, Some(Done | ClosedUnverified | Stopping))
        || view.owner_decision.is_some()
        || owner_integration(view).is_some()
    {
        return None;
    }
    if let Some(hold) =
        task_queue_hold(view).filter(|hold| hold.kind != QueueHoldKind::OwnerIntegration)
    {
        return Some(if hold.kind == QueueHoldKind::Continuation {
            fact(plain_stop(Some(&hold.reason)), "st-warn", "pause")
        } else {
            fact(plain_reason(Some(&hold.reason), ""), "st-warn", "alert")
        });
    }
    let status = view.task.status?;
    if let Some(continuation) = view
        .task
        .projection
        .as_ref()
        .and_then(|p| p.automatic_continuation.as_ref())
        .filter(|c| c.is_object())
    {
        if continuation["lastContinuationReason"] == "native_exit_recheck_timeout" {
            return Some(fact(
                plain_reason(Some("native_exit_recheck_timeout"), ""),
                "st-warn",
                "hourglass",
            ));
        }
        if status == Paused {
            if let Some(pause) = continuation.get("pause").filter(|p| p.is_object()) {
                return Some(fact(
                    plain_stop(pause["reason"].as_str()),
                    "st-warn",
                    "pause",
                ));
            }
        }
        if status == Working {
            if let Some(reason) = continuation["lastContinuationReason"]
                .as_str()
                .filter(|r| !r.is_empty() && view.task.projection.as_ref().is_some_and(|p| {
                    !matches!(p.phase.as_str(), "review" | "verification" | "finalizing" | "result")
                }))
            {
                return Some(working_fact(format!(
                    "Automatic continuation: {}",
                    plain_reason(Some(reason), "")
                )));
            }
        }
        if issue(view) == Some("automatic_continuation_pending") {
            return Some(fact(
                "Preparing automatic continuation",
                "st-idle",
                "hourglass",
            ));
        }
    }
    if view.sprint.as_ref()?.run_mode != SprintRunMode::Automatic {
        return None;
    }
    if view
        .presentation()
        .conflict
        .is_some_and(|c| c != ConflictState::None)
    {
        return Some(fact("Integration conflict", "st-bad", "alert"));
    }
    Some(match status {
        Review => fact(
            "Result recorded; awaiting automatic acceptance",
            "st-idle",
            "hourglass",
        ),
        ReadyToMerge => fact(
            if acceptance_from(view, board_acceptance).is_some() {
                "Accepted; awaiting automatic finish"
            } else {
                "Awaiting automatic finish"
            },
            "st-idle",
            "hourglass",
        ),
        NeedsYou => fact(plain_reason(issue(view), "Run waiting"), "st-idle", "pause"),
        Paused => fact(plain_reason(issue(view), "Paused"), "st-idle", "pause"),
        Failed | Cancelled => fact(
            plain_reason(issue(view), status_word(Some(status))),
            "st-warn",
            "x-circle",
        ),
        _ => return None,
    })
}

fn wait_fact(view: &TaskView, rows: &ProjectSnapshot) -> Option<String> {
    use TaskStatus::*;
    if view.unknown
        || view.column == ColumnId::Archive
        || view.process() != Some(ProcessState::Live)
    {
        return None;
    }
    let projection = view.task.projection.as_ref()?;
    let status = view.task.status?;
    if projection
        .warnings
        .iter()
        .any(|w| w == "owner_question_authoring_pending")
    {
        return Some("The coordinator is deciding the next step".into());
    }
    let resource = (status == Working)
        .then(|| {
            projection
                .warnings
                .iter()
                .find_map(|w| resource_wait_label(Some(w)))
        })
        .flatten()
        .map(str::to_owned);
    let text = view
        .dependency_owner_input()
        .then(|| "Send an update to unblock the dependency".to_owned())
        .or_else(|| {
            warning(view, "stale_scheduling_wait").then(|| {
                plain_reason(
                    projection.wait_reason.as_deref(),
                    "Waiting for a runtime dependency",
                )
            })
        })
        .or(resource)
        .or_else(|| {
            projection
                .warnings
                .iter()
                .any(|w| {
                    matches!(
                        w.as_str(),
                        "waiting_for_provider_capacity" | "waiting_for_engine_capacity"
                    )
                })
                .then(|| plain_reason(issue(view), "Waiting for an engine connection"))
        })
        .or_else(|| {
            let sprint_queue = warning(view, "waiting_for_sprint_turn");
            if !matches!(status, Working | NeedsYou)
                || !(sprint_queue || warning(view, "waiting_for_files"))
            {
                return None;
            }
            if let Some(wait) = &projection.files_wait {
                let holder = TaskId::from(wait.holder_task_id.as_str());
                if holder != view.key.task_id {
                    if let Some(title) = rows.tasks.get(&holder).and_then(|task| task_title(task)) {
                        if sprint_queue {
                            return Some(format!(
                                "Waiting for the task “{title}” in the sprint queue"
                            ));
                        }
                        return Some(format!(
                            "Waiting for the task “{title}” to release {}",
                            wait.release_target
                        ));
                    }
                }
            }
            Some(plain_reason(
                projection.wait_reason.as_deref().or_else(|| issue(view)),
                if sprint_queue {
                    "Waiting for a turn in the sprint queue"
                } else {
                    "Waiting for another task to release files"
                },
            ))
        })
        .or_else(|| {
            (view.running == 0
                && projection
                    .orchestration_waits
                    .iter()
                    .any(|w| w.reason == "external_outage"))
            .then(|| "Waiting for service".into())
        })
        .or_else(|| view.runtime_activity_wait().map(str::to_owned))?;
    if status == Working
        && !warning(view, "stale_wait_no_active_work")
        && view
            .checkout_wait_work_continues()
            .unwrap_or(view.running > 0)
    {
        let mut chars = text.chars();
        if let Some(first) = chars.next() {
            return Some(format!(
                "Work continues; {}{}",
                first.to_lowercase(),
                chars.as_str()
            ));
        }
    }
    Some(text)
}

fn draft_fact(
    view: &TaskView,
    rows: &ProjectSnapshot,
    pending: Option<&SprintOrderPending>,
    held: bool,
) -> Fact {
    if held {
        return fact("Waits for a sprint revision", "st-idle", "hourglass");
    }
    let sprint = view.sprint.as_deref();
    if let Some(wait) = sprint.and_then(|s| sprint_output_wait(s, &view.key.task_id, pending)) {
        return fact(wait, "st-warn", "hourglass");
    }
    let mode = sprint.map(|s| s.run_mode);
    if let Some(dependency) = view.task.dependencies.iter().flatten().find(|id| {
        let Some(task) = rows.tasks.get(id) else {
            return true;
        };
        let overlay = rows.overlays.get(id).map(Arc::as_ref);
        !dependency_ready(task, overlay, mode)
    }) {
        let title = rows
            .tasks
            .get(dependency)
            .and_then(|task| task_title(task))
            .unwrap_or("another task");
        return fact(format!("Waits for {title}"), "st-idle", "hourglass");
    }
    let Some(sprint) = sprint else {
        return fact("Draft, ready to start", "st-idle", "");
    };
    let title = sprint_title(sprint);
    let text = match pending {
        Some(row) if row.next => format!("Next in {title}"),
        Some(row) => match row.rank {
            Some(rank) => {
                let place = if sprint.run_mode == SprintRunMode::Manual {
                    "Suggested"
                } else {
                    "Queued"
                };
                format!("{place} {} in {title}", ordinal(rank))
            }
            None => format!("{} · {title}", order_reason_text(row.reason.as_deref())),
        },
        None => format!("Queued in {title}"),
    };
    fact(text, "st-idle", "layers")
}

fn order_reason_text(reason: Option<&str>) -> &'static str {
    if let Some(text) = reason.and_then(deliverable_wait_text) {
        return text;
    }
    match reason {
        Some("task_missing") => "Task details not loaded",
        Some("task_state_unknown") => "Task state unknown",
        Some("sprint_closed") => "Sprint closed",
        Some("queue_paused") => "Queue paused",
        Some("queue_held") => "Queue held",
        Some("queue_complete") => "Queue complete",
        Some("queue_blocked") => "Queue blocked",
        Some("dependencies_blocked") => "Waits for a prerequisite",
        Some("native_worktree_unavailable") => "Worktree unavailable",
        Some("sprint_revision_pending") => "Waits for a sprint revision",
        _ => "Not in the order",
    }
}

/// The automatic-finish word is shared with the sprint member selector.
/// Older records have no commit observation, and are not "Already in" the target.
pub fn automatic_finish_text(integration: &Integration) -> String {
    match integration.committed {
        Some(true) => format!("Done · Committed to {}", integration.target_branch),
        Some(false) => format!("Done · Already in {}", integration.target_branch),
        None => "Done".into(),
    }
}

fn acceptance_from<'a>(
    view: &'a TaskView,
    board_acceptance: Option<&'a Acceptance>,
) -> Option<&'a Acceptance> {
    match view.overlay.as_deref() {
        Some(overlay) => overlay.acceptance.as_ref(),
        None => board_acceptance,
    }
}

fn result_digest_changed(view: &TaskView, result: &ResultRecord) -> bool {
    view.presentation().workspace_digest.as_deref() != Some(result.digest.as_str())
}

fn status_fact(
    view: &TaskView,
    rows: &ProjectSnapshot,
    pending: Option<&SprintOrderPending>,
    held: bool,
) -> Fact {
    use TaskStatus::*;
    let saved = view.presentation();
    let conflict = saved.conflict.filter(|c| *c != ConflictState::None);
    if let Some(merge) = &saved.merge {
        let handoff = merge.handoff.as_ref().map(|h| h.state.as_str());
        if conflict.is_some()
            && (merge.git_state.as_deref() == Some("unknown")
                || matches!(handoff, Some("unknown" | "dispatch_unknown")))
        {
            return fact("Merge outcome unconfirmed", "st-warn", "alert");
        }
        if handoff == Some("active") && conflict == Some(ConflictState::Resolving) {
            return fact("App handoff recorded", "st-run", "loader");
        }
        match merge.fresh_checks.as_ref().map(|c| c.state.as_str()) {
            Some("not_requested") => return fact("Fresh checks not requested", "st-warn", "alert"),
            Some("request_unknown") => {
                return fact("Fresh-check request unconfirmed", "st-warn", "alert")
            }
            _ => {}
        }
    }
    if warning(view, "engine_launch_failed") {
        return fact(
            plain_reason(issue(view), "The engine could not start"),
            "st-bad",
            "alert",
        );
    }
    if warning(view, "engine_launch_retrying") {
        return fact(
            plain_reason(issue(view), "Starting the engine again"),
            "st-warn",
            "hourglass",
        );
    }
    if saved
        .spend
        .as_ref()
        .is_some_and(|spend| spend.retry_not_before.is_some())
    {
        return fact(
            "Waiting to retry after an engine connection failure",
            "st-warn",
            "hourglass",
        );
    }
    if view.task.status == Some(Done) && warning(view, "owner_completed_externally") {
        return fact("Done outside the app", "st-idle", "circle");
    }
    if let Some(phase) = observed_phase(view) {
        if phase == "recovery" && view.process() == Some(ProcessState::Live) {
            let code = issue(view).unwrap_or_default().trim();
            let interrupted = matches!(code, "" | "turn_interrupted" | "native_recovery_failed")
                || code.ends_with("_outcome_unknown")
                || code.ends_with("_unconfirmed");
            return fact(
                if interrupted {
                    "Turn interrupted; waiting for your message"
                } else {
                    "Stopped; waiting for your message"
                },
                "st-warn",
                "pause",
            );
        }
        return fact(
            plain_phase(phase),
            "st-idle",
            if phase == "paused" || view.task.status == Some(Paused) {
                "pause"
            } else {
                ""
            },
        );
    }
    match conflict {
        Some(ConflictState::Conflict) => {
            return fact(format!("Conflict with {}", view.target), "st-bad", "alert")
        }
        Some(ConflictState::Resolving) => return working_fact("Resolving the conflict"),
        Some(ConflictState::Failed) => {
            return fact("Automatic resolution failed", "st-bad", "alert")
        }
        _ => {}
    }
    let result = view.overlay.as_ref().and_then(|row| row.result.as_ref());
    let acceptance = acceptance_from(view, rows.board_acceptance(&view.key.task_id));
    let git = view.overlay.as_ref().and_then(|row| row.git.as_ref());
    match view.task.status {
        Some(Draft) => draft_fact(view, rows, pending, held),
        Some(Working) if view.running > 0 => working_fact(format!(
            "Executing, {} worker{}",
            view.running,
            if view.running == 1 { "" } else { "s" }
        )),
        Some(Working) => working_fact("Executing"),
        Some(Failed) => fact("Run failed", "st-bad", "x-circle"),
        Some(Cancelled) => fact("Run cancelled", "st-idle", "x-circle"),
        Some(Paused) => fact("Paused by you", "st-idle", "pause"),
        Some(Stopping) => fact("Stopping", "st-warn", "hourglass"),
        Some(NeedsYou) => fact(
            issue(view).filter(|s| !s.is_empty()).map_or_else(
                || "Waiting for you".into(),
                |s| {
                    format!(
                        "Asks: {}",
                        plain_reason(Some(without_question_prefix(s)), s)
                    )
                },
            ),
            "st-warn",
            "",
        ),
        Some(Review) => {
            if result.is_some_and(|r| result_digest_changed(view, r)) {
                return fact("Stale result, workspace changed", "st-warn", "alert");
            }
            let checks = result.map_or(&[][..], |r| r.checks.as_slice());
            let text = if checks.is_empty() {
                "No checks reported".into()
            } else {
                let passed = checks
                    .iter()
                    .filter(|c| {
                        c.kind != Some(CheckKind::Manual) && c.outcome == CheckOutcome::Passed
                    })
                    .count();
                format!("Checks {passed}/{}", checks.len())
            };
            fact(text, "st-idle", "")
        }
        Some(ReadyToMerge) => {
            if same_branch(&view.task, &view.target) {
                return fact(
                    ready_label(&view.task, view.overlay.as_deref(), &view.target),
                    "st-idle",
                    "check",
                );
            }
            if let Some(git) = git.filter(|g| g.already_in_target) {
                return fact(
                    format!("Already in {}", git.target_branch),
                    "st-idle",
                    "check",
                );
            }
            let Some(acceptance) = acceptance else {
                let by = if saved.resolved_by.as_deref() == Some("you") {
                    "Resolved by you"
                } else {
                    "Resolved automatically"
                };
                return fact(
                    format!("{by}, review v{}", result.map_or(1, |r| r.version)),
                    "st-warn",
                    "eye",
                );
            };
            if saved
                .integration
                .as_ref()
                .is_some_and(|i| i.method == IntegrationMethod::Pr)
            {
                return fact("Pull request open, not merged", "st-idle", "merge");
            }
            let text = if acceptance.automatic == Some(true) {
                "Automatically accepted"
            } else {
                "Accepted"
            };
            fact(
                format!("{text}{}", accepted_version_suffix(acceptance)),
                "st-ok",
                "",
            )
        }
        Some(Done) => {
            if let Some(integration) = &saved.integration {
                if integration.automatic == Some(true) {
                    return fact(automatic_finish_text(integration), "st-idle", "check");
                }
                if integration.method == IntegrationMethod::Commit {
                    return fact(
                        format!("Committed to {}", integration.target_branch),
                        "st-idle",
                        "check",
                    );
                }
            }
            match saved.closed_as {
                Some(ClosedAs::External) => fact("Done outside the app", "st-idle", "circle"),
                Some(ClosedAs::AsIs) => {
                    let text = if let Some(acceptance) = acceptance.filter(|_| {
                        view.overlay.is_none() && saved.not_verified_by_cortex != Some(true)
                    }) {
                        format!(
                            "Closed as is, accepted{}",
                            accepted_version_suffix(acceptance)
                        )
                    } else {
                        closed_as_is(view)
                    };
                    fact(text, "st-idle", "circle")
                }
                Some(ClosedAs::Cancel) => fact("Cancelled", "st-idle", "x-circle"),
                _ => fact(
                    if saved.work == Some(WorkState::Merged) {
                        "Merged"
                    } else {
                        "Done"
                    },
                    "st-merge",
                    "merge",
                ),
            }
        }
        Some(ClosedUnverified) => fact("Closed by you · Not verified", "st-idle", "alert"),
        None => fact("Process state unknown", "st-idle", "help"),
    }
}

fn task_fact(
    view: &TaskView,
    rows: &ProjectSnapshot,
    pending: Option<&SprintOrderPending>,
    held: bool,
) -> Fact {
    if view.task.status == Some(TaskStatus::ClosedUnverified)
        || view.column == ColumnId::ClosedUnverified
    {
        return fact("Closed by you · Not verified", "st-idle", "alert");
    }
    if view.column == ColumnId::Archive {
        return fact("Archived", "", "archive");
    }
    if view.unknown {
        if view.offline() {
            return fact(
                format!("Last known: {}", status_word(view.task.status)),
                "st-idle",
                "help",
            );
        }
        if view.task.status == Some(TaskStatus::Stopping) {
            return fact("Stop not confirmed", "st-warn", "hourglass");
        }
        if warning(view, "cancelled_worker_stopping") {
            let reason = issue(view)
                .filter(|s| s.starts_with("cancelled_worker_stopping"))
                .unwrap_or("cancelled_worker_stopping");
            let text = plain_stop(Some(reason));
            return fact(
                text.split('.').next().unwrap_or(&text),
                "st-warn",
                "hourglass",
            );
        }
        return fact("Process state unknown", "st-idle", "help");
    }
    if let Some(decision) = &view.owner_decision {
        return match decision {
            Decision::Question(q) => fact(&q.text, "st-warn", "question"),
            Decision::Permission(p) => fact(&p.text, "st-warn", "shield"),
        };
    }
    if let Some(hold) = owner_integration(view) {
        return fact(plain_reason(Some(&hold.reason), ""), "st-warn", "merge");
    }
    if let Some(wait) = &view.resource_wait {
        let icon = if view.dependency_owner_input() {
            "question"
        } else {
            "hourglass"
        };
        return fact(wait, "st-warn", icon);
    }
    automatic_status_fact(view, rows.board_acceptance(&view.key.task_id))
        .unwrap_or_else(|| status_fact(view, rows, pending, held))
}

fn without_question_prefix(text: &str) -> &str {
    const PREFIX: &str = "question:";
    if text
        .get(..PREFIX.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(PREFIX))
    {
        text[PREFIX.len()..].trim_start()
    } else {
        text
    }
}

/// The compact board row may replace a status fact with a decision line.
pub fn card_fact(view: &TaskView) -> Fact {
    let notice = view
        .task
        .projection
        .as_ref()
        .is_some_and(|p| !p.warnings.is_empty())
        || observed_phase(view).is_some();
    if view.unknown
        || notice
        || view.resource_wait.is_some()
        || automatic_status_fact(view, None).is_some()
        || view.owner_decision.is_some()
        || owner_integration(view).is_some()
    {
        return view.fact.clone();
    }
    let conflict = view
        .presentation()
        .conflict
        .is_some_and(|c| c != ConflictState::None);
    let waiting = view.column == ColumnId::Needs
        && (view.task.status == Some(TaskStatus::NeedsYou) || conflict);
    if waiting || matches!(view.column, ColumnId::Review | ColumnId::Merge) {
        let (kind, text) = attention(view);
        let (tone, icon) = match kind {
            "Review"
                if view
                    .overlay
                    .as_ref()
                    .and_then(|r| r.result.as_ref())
                    .is_some_and(|r| result_digest_changed(view, r)) =>
            {
                ("st-warn", "alert")
            }
            "Review" => ("st-warn", "eye"),
            "Finish" => ("st-ok", "merge"),
            "Conflict" => ("st-bad", "alert"),
            "Permission" => ("st-warn", "shield"),
            "Question" => ("st-warn", "question"),
            _ => ("st-bad", "pause"),
        };
        return fact(text, tone, icon);
    }
    if view.task.status == Some(TaskStatus::Working) && !conflict {
        return Fact {
            text: "Working".into(),
            ..view.fact.clone()
        };
    }
    view.fact.clone()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InboxKey {
    Task(TaskKey),
    Sprint(SprintKey),
}

#[derive(Default)]
pub struct HomeView {
    pub projects: Vec<Arc<ProjectSummary>>,
    pub needs: Vec<Arc<TaskView>>,
    pub working: Vec<Arc<TaskView>>,
    pub review: Vec<Arc<TaskView>>,
    pub merge: Vec<Arc<TaskView>>,
    pub attention: Vec<InboxRow>,
}

pub fn home_view(index: &WorkspaceIndex, machine: &MachineId) -> HomeView {
    let projects: Vec<_> = index
        .summaries
        .rows()
        .iter()
        .filter(|(key, _)| &key.machine_id == machine)
        .map(|(_, project)| project.clone())
        .collect();
    let mut result = HomeView {
        attention: inbox_items(index, Some(machine)),
        ..Default::default()
    };
    for view in projects.iter().flat_map(|project| &project.views) {
        match view.column {
            ColumnId::Needs => result.needs.push(view.clone()),
            ColumnId::Work => result.working.push(view.clone()),
            ColumnId::Review => result.review.push(view.clone()),
            ColumnId::Merge => result.merge.push(view.clone()),
            _ => {}
        }
    }
    result.projects = projects;
    result
}

pub fn reconcile_inbox(
    rows: &mut KeyedRows<InboxKey, InboxRow>,
    index: &WorkspaceIndex,
    machine: Option<&MachineId>,
) -> ChangeSet<InboxKey, InboxRow> {
    rows.reconcile(
        inbox_items(index, machine)
            .into_iter()
            .map(|row| (row.key.clone(), row)),
    )
    .expect("unique scoped inbox rows")
}

pub fn revision_held(graph: &LiveSprintGraph) -> BTreeSet<TaskId> {
    graph
        .revisions
        .iter()
        .flatten()
        .filter(|revision| {
            !matches!(
                revision.status,
                SprintRevisionStatus::Applied
                    | SprintRevisionStatus::Rejected
                    | SprintRevisionStatus::ApplyRefused
                    | SprintRevisionStatus::Superseded
            ) && !(revision.status == SprintRevisionStatus::AwaitingOwner && revision.applied)
        })
        .flat_map(|revision| revision.held.iter().cloned())
        .collect()
}

pub fn side_word(view: &TaskView) -> &str {
    if view
        .owner_hold
        .as_ref()
        .is_some_and(|hold| hold.needs_owner)
    {
        return "Needs you";
    }
    match view.column {
        ColumnId::Work => {
            if view.task.status == Some(TaskStatus::Stopping) {
                "Stopping"
            } else if warning(view, "stale_wait_no_active_work") {
                "Waiting"
            } else if let Some(continues) = view
                .resource_wait
                .as_ref()
                .and_then(|_| view.checkout_wait_work_continues())
            {
                if continues && view.task.status == Some(TaskStatus::Working) {
                    "Working"
                } else {
                    "Waiting"
                }
            } else if view.resource_wait.is_some()
                && view.running == 0
                && (view.dependency_owner_input() || view.runtime_activity_wait().is_some())
            {
                "Waiting"
            } else if view.running > 0 {
                "Working"
            } else {
                view.resource_wait.as_deref().unwrap_or(if view.unknown {
                    "Not confirmed"
                } else {
                    "Working"
                })
            }
        }
        ColumnId::Needs if view.task.status == Some(TaskStatus::Paused) => "Paused",
        ColumnId::Needs => "Needs you",
        ColumnId::Done => "Done",
        ColumnId::ClosedUnverified => "Closed",
        ColumnId::Review => "Review",
        ColumnId::Archive => "Archived",
        _ if view.has_git == Some(false) || same_branch(&view.task, &view.target) => "Finish",
        _ => "Merge",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxRow {
    pub key: InboxKey,
    pub kind: &'static str,
    pub ask: String,
    pub where_: String,
}

pub fn inbox_items(index: &WorkspaceIndex, machine: Option<&MachineId>) -> Vec<InboxRow> {
    let scoped = |id: &MachineId| machine.is_none_or(|requested| requested == id);
    let tasks = |column| {
        index
            .views
            .rows()
            .iter()
            .filter(move |(key, view)| {
                scoped(&key.project.machine_id) && view.column == column && awaits_owner(view)
            })
            .map(move |(key, view)| {
                let (kind, text) = attention(view);
                InboxRow {
                    key: InboxKey::Task(key.clone()),
                    kind,
                    ask: text,
                    where_: placed(
                        view.machine.as_deref(),
                        format!("{} / {}", view.project.name, view.title()),
                    ),
                }
            })
    };
    let planning = index
        .summaries
        .rows()
        .iter()
        .filter(|(key, summary)| scoped(&key.machine_id) && !summary.offline)
        .flat_map(|(key, summary)| {
            summary.sprints.iter().filter_map(move |sprint| {
                if sprint.archived_at.is_some() {
                    return None;
                }
                let facts = summary.planning_facts.get(&sprint.id);
                let planning = sprint.planning_task_id.as_ref().and_then(|id| {
                    index.planning.get(&TaskKey {
                        project: key.clone(),
                        task_id: id.clone(),
                    })
                });
                let decision = planning.and_then(|view| view.owner_decision.as_ref());
                let failure = facts
                    .filter(|facts| !facts.owner_stopped)
                    .and_then(|facts| facts.failure_text.as_ref());
                if failure.is_none()
                    && sprint.planning != SprintPlanning::Question
                    && decision.is_none()
                {
                    return None;
                }
                let ask = failure.cloned().unwrap_or_else(|| match decision {
                    Some(Decision::Question(q)) => q.text.clone(),
                    Some(Decision::Permission(p)) => p.text.clone(),
                    None => facts
                        .and_then(|facts| facts.last_question.clone())
                        .unwrap_or_else(|| "Planning question".into()),
                });
                Some(InboxRow {
                    key: InboxKey::Sprint(SprintKey {
                        project: key.clone(),
                        sprint_id: sprint.id.clone(),
                    }),
                    kind: if failure.is_some() {
                        "Planning failed"
                    } else {
                        "Planning"
                    },
                    ask,
                    where_: placed(
                        summary.machine.as_deref(),
                        format!("{} / {}", summary.project.name, sprint_title(sprint)),
                    ),
                })
            })
        });
    tasks(ColumnId::Needs)
        .chain(planning)
        .chain(tasks(ColumnId::Review))
        .chain(tasks(ColumnId::Merge))
        .collect()
}

fn attention(view: &TaskView) -> (&'static str, String) {
    if let Some(hold) = owner_integration(view) {
        return ("Finish", plain_reason(Some(&hold.reason), ""));
    }
    if view.column == ColumnId::Needs {
        if let Some(decision) = &view.owner_decision {
            return match decision {
                Decision::Question(q) => ("Question", q.text.clone()),
                Decision::Permission(p) => ("Permission", p.text.clone()),
            };
        }
        if view
            .presentation()
            .conflict
            .is_some_and(|c| c != ConflictState::None)
        {
            return ("Conflict", format!("Merge conflict with {}", view.target));
        }
        let issue = issue(view).unwrap_or_default();
        let lower = issue.to_ascii_lowercase();
        if lower.contains("permission") {
            return ("Permission", issue.into());
        }
        if lower.contains("question") {
            let text = without_question_prefix(issue);
            return (
                "Question",
                if text.is_empty() { issue } else { text }.into(),
            );
        }
        return match view.task.status {
            Some(TaskStatus::Paused) => ("Paused", "Paused by you. Resume it, or close it".into()),
            Some(TaskStatus::Failed) => ("Failed", view.fact.text.clone()),
            Some(TaskStatus::Cancelled) => ("Cancelled", view.fact.text.clone()),
            _ => (
                "Decision",
                if issue.is_empty() {
                    "Waiting for you".into()
                } else {
                    plain_stop(Some(issue))
                },
            ),
        };
    }
    if view.column == ColumnId::Review {
        let Some(result) = view.overlay.as_ref().and_then(|row| row.result.as_ref()) else {
            return ("Review", "Review".into());
        };
        if result_digest_changed(view, result) {
            return (
                "Review",
                "The result is stale: the workspace changed after it".into(),
            );
        }
        let parts: Vec<_> = [
            (CheckOutcome::Passed, "passed"),
            (CheckOutcome::Failed, "failed"),
            (CheckOutcome::NotRun, "not run"),
            (CheckOutcome::Unverified, "unverified"),
        ]
        .into_iter()
        .filter_map(|(outcome, label)| {
            let count = result
                .checks
                .iter()
                .filter(|check| check.kind != Some(CheckKind::Manual) && check.outcome == outcome)
                .count();
            (count > 0).then(|| format!("{count} {label}"))
        })
        .collect();
        let checks = if parts.is_empty() {
            ", no checks reported".into()
        } else {
            format!(": {}", parts.join(", "))
        };
        return (
            "Review",
            format!("Result v{} is ready{checks}", result.version),
        );
    }
    let from = match view.checkout() {
        Some(Checkout::Main { branch } | Checkout::Worktree { branch, .. }) => branch.as_str(),
        None => "",
    };
    let into = if from.is_empty() || from == view.target {
        String::new()
    } else {
        format!(": {from} into {}", view.target)
    };
    ("Finish", format!("{}{into}", view.fact.text))
}

fn placed(machine: Option<&Machine>, text: String) -> String {
    if let Some(machine) = machine.filter(|m| m.kind == MachineKind::Remote) {
        format!("{} / {text}", machine.name)
    } else {
        text
    }
}

pub fn sprint_title(sprint: &Sprint) -> &str {
    sprint
        .title
        .as_deref()
        .unwrap_or_else(|| sprint.description.lines().next().unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq)]
pub enum SideRow {
    Task { view: Arc<TaskView>, child: bool },
    Sprint(Arc<Sprint>),
}

pub trait SideKeep {
    fn task(&self, view: &TaskView) -> bool;
    fn sprint(&self, key: &SprintKey) -> bool;
}

pub fn side_rows(
    summary: &ProjectSummary,
    keep: Option<&dyn SideKeep>,
    limit: usize,
) -> Vec<SideRow> {
    let sprints: Vec<_> = [false, true]
        .into_iter()
        .flat_map(|complete| {
            summary
                .sprints
                .iter()
                .filter(move |s| (s.queue_state == QueueState::Complete) == complete)
        })
        .collect();
    let ids: BTreeSet<_> = sprints.iter().map(|s| &s.id).collect();
    let mut children = BTreeMap::<_, Vec<_>>::new();
    let mut before = Vec::new();
    let mut after = Vec::new();
    for column in [
        ColumnId::Needs,
        ColumnId::Work,
        ColumnId::Review,
        ColumnId::Merge,
        ColumnId::Done,
        ColumnId::ClosedUnverified,
    ] {
        for view in summary.views.iter().filter(|v| v.column == column) {
            let parent = view.sprint.as_ref().filter(|s| ids.contains(&s.id));
            if column.finished()
                && (!keep.is_some_and(|keep| keep.task(view))
                    || parent.is_some_and(|s| s.queue_state != QueueState::Complete))
            {
                continue;
            }
            let row = SideRow::Task {
                view: view.clone(),
                child: parent.is_some(),
            };
            if let Some(parent) = parent {
                children.entry(&parent.id).or_default().push(row);
            } else if column == ColumnId::Needs || column.finished() {
                before.push(row);
            } else {
                after.push(row);
            }
        }
    }
    before
        .into_iter()
        .chain(sprints.into_iter().flat_map(|s| {
            std::iter::once(SideRow::Sprint(s.clone()))
                .chain(children.remove(&s.id).unwrap_or_default())
        }))
        .chain(after)
        .take(limit)
        .collect()
}

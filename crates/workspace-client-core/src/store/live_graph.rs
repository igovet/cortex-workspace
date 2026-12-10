use super::selectors::{TaskView, WorkspaceIndex};
use crate::model::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphDemand {
    pub sprint: SprintKey,
    pub key: LiveGraphKey,
    /// The order bound to the outstanding request; late replies must match.
    pub order: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveGraphKey {
    pub run_mode: SprintRunMode,
    pub queue_state: QueueState,
    pub planning: SprintPlanning,
    pub archived_at: Option<i64>,
    pub approved_version: Option<u64>,
    pub queue_hold: Option<String>,
    pub connection: Option<ConnectionState>,
    pub members: Vec<MemberKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberKey {
    pub id: TaskId,
    pub status: Option<TaskStatus>,
    pub phase: Option<String>,
    pub execution: Option<ExecutionId>,
    pub dependencies: Option<Vec<TaskId>>,
    pub acceptance: Option<AcceptanceVersion>,
}

pub fn graph_key(index: &WorkspaceIndex, key: &SprintKey, sprint: &Sprint) -> LiveGraphKey {
    LiveGraphKey {
        run_mode: sprint.run_mode,
        queue_state: sprint.queue_state,
        planning: sprint.planning,
        archived_at: sprint.archived_at,
        approved_version: sprint.materialized_version,
        queue_hold: sprint
            .automatic_queue
            .as_ref()
            .map(|q| q.hold_id.clone().unwrap_or_else(|| q.code.clone())),
        connection: index
            .summaries
            .get(&key.project)
            .and_then(|row| row.machine.as_ref())
            .map(|m| m.connection.state),
        members: sprint
            .task_ids
            .iter()
            .map(|id| {
                let item = index.task(&TaskKey {
                    project: key.project.clone(),
                    task_id: id.clone(),
                });
                MemberKey {
                    id: id.clone(),
                    status: item.and_then(|v| v.task.status),
                    phase: item
                        .and_then(|v| v.task.projection.as_ref())
                        .map(|p| p.phase.clone()),
                    execution: item.and_then(|v| v.task.execution_id.clone()),
                    dependencies: item.and_then(|v| v.task.dependencies.clone()),
                    acceptance: item
                        .and_then(|v| v.overlay.as_ref()?.acceptance.as_ref())
                        .map(|a| a.version.clone()),
                }
            })
            .collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphStatus {
    #[default]
    Loading,
    Ready,
    Unsupported,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveGraphState {
    pub status: GraphStatus,
    pub graph: Option<LiveSprintGraph>,
    pub message: Option<String>,
}

impl LiveGraphState {
    pub fn loading(&mut self) {
        self.status = GraphStatus::Loading;
        self.message = None;
    }

    pub fn mark_stale(&mut self) {
        self.refuse(false, "The connection changed.".into());
    }

    pub fn refuse(&mut self, unsupported: bool, message: String) {
        self.status = if unsupported {
            GraphStatus::Unsupported
        } else {
            GraphStatus::Failed
        };
        self.message = Some(message);
    }

    pub fn install(&mut self, graph: LiveSprintGraph) {
        if graph.contract_version != 1 {
            self.graph = None;
            self.refuse(true, "Unsupported live sprint graph version.".into());
            return;
        }
        if !valid_graph(&graph) {
            self.refuse(false, "Invalid live sprint graph.".into());
            return;
        }
        self.status = GraphStatus::Ready;
        self.graph = Some(graph);
        self.message = None;
    }

    pub fn confirmed(&self) -> Option<&LiveSprintGraph> {
        (self.status == GraphStatus::Ready)
            .then_some(self.graph.as_ref())
            .flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphSource {
    Service,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveModel {
    pub source: GraphSource,
    pub items: Vec<PlanItem>,
    pub members: BTreeMap<TaskId, LiveSprintMember>,
    pub priority: Vec<TaskId>,
    pub order: Option<SprintOrder>,
    pub revision: Option<String>,
    pub unread: usize,
    pub why: Option<String>,
    pub created: BTreeMap<String, TaskId>,
    pub divergence: Option<String>,
    pub queue_note: Option<&'static str>,
    pub stale: Option<String>,
}

pub fn live_model(
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
    state: Option<&LiveGraphState>,
) -> LiveModel {
    let get = |id: &TaskId| {
        index
            .task(&TaskKey {
                project: key.project.clone(),
                task_id: id.clone(),
            })
            .map(|row| row.as_ref())
    };
    let offline = index.summaries.get(&key.project).is_some_and(|s| s.offline);
    let status = state.map(|s| s.status).unwrap_or_default();
    let message = state.and_then(|s| s.message.as_deref());
    let queue_note = (sprint.queue_state == QueueState::Running && sprint.run_mode != SprintRunMode::Manual
        && sprint.archived_at.is_none()).then_some("The queue is running, so this can change which task starts next. Pause the queue first if nothing should start in between.");
    let Some(graph) = state
        .and_then(|s| s.graph.as_ref())
        .filter(|g| g.contract_version == 1 && g.sprint_id == key.sprint_id)
    else {
        let known: BTreeSet<_> = sprint.task_ids.iter().collect();
        return LiveModel {
            source: GraphSource::Local,
            items: sprint
                .task_ids
                .iter()
                .map(|id| {
                    item(
                        id,
                        get(id),
                        get(id).and_then(|v| v.task.dependencies.as_deref()),
                        &known,
                    )
                })
                .collect(),
            members: BTreeMap::new(),
            priority: sprint.task_ids.clone(),
            order: None,
            revision: None,
            unread: sprint
                .task_ids
                .iter()
                .filter(|id| get(id).is_none())
                .count(),
            why: Some(match status {
                GraphStatus::Unsupported => {
                    "This machine's service cannot change sprint links.".into()
                }
                GraphStatus::Failed => format!(
                    "The live graph could not be read: {}.",
                    message.unwrap_or("try again")
                ),
                _ if offline => "The machine is offline.".into(),
                _ => "Reading the live graph…".into(),
            }),
            created: BTreeMap::new(),
            divergence: None,
            queue_note,
            stale: None,
        };
    };
    let shown: Vec<_> = graph
        .members
        .iter()
        .filter(|m| m.read_status != LiveMemberRead::Purged)
        .collect();
    let known: BTreeSet<_> = shown.iter().map(|m| &m.task_id).collect();
    let items = shown
        .iter()
        .map(|m| {
            item(
                &m.task_id,
                (m.read_status == LiveMemberRead::Confirmed)
                    .then(|| get(&m.task_id))
                    .flatten(),
                m.dependencies.as_deref(),
                &known,
            )
        })
        .collect();
    let unread = shown
        .iter()
        .filter(|m| {
            m.read_status != LiveMemberRead::Confirmed
                || m.dependencies.is_none()
                || get(&m.task_id).is_none()
        })
        .count();
    let created: BTreeMap<_, _> = graph
        .members
        .iter()
        .filter_map(|m| Some((m.approved_plan_key.clone()?, m.task_id.clone())))
        .collect();
    let why = if offline {
        Some("The machine is offline.".into())
    } else if status == GraphStatus::Failed {
        Some(format!(
            "The live graph could not be read again: {}.",
            message.unwrap_or("try again")
        ))
    } else if status == GraphStatus::Loading {
        Some("Reading the live graph…".into())
    } else if !graph.complete || unread != 0 {
        Some(format!(
            "{} could not be read, so links cannot be changed until the sprint reads completely.",
            plural(unread, "task")
        ))
    } else if sprint.archived_at.is_some() {
        Some("This sprint is closed.".into())
    } else {
        None
    };
    let current_order = status == GraphStatus::Ready
        && graph.order.mode == sprint.run_mode
        && graph.order.queue_state == sprint.queue_state;
    LiveModel {
        source: GraphSource::Service,
        items,
        members: graph
            .members
            .iter()
            .map(|m| (m.task_id.clone(), m.clone()))
            .collect(),
        priority: graph
            .priority
            .iter()
            .filter(|id| known.contains(id))
            .cloned()
            .collect(),
        order: current_order.then(|| graph.order.clone()),
        revision: Some(graph.graph_revision.clone()),
        unread,
        why,
        divergence: divergence(sprint, graph, &created),
        created,
        queue_note,
        stale: (status == GraphStatus::Failed)
            .then(|| message.unwrap_or("The last read failed.").into()),
    }
}

fn item(
    id: &TaskId,
    view: Option<&TaskView>,
    dependencies: Option<&[TaskId]>,
    show: &BTreeSet<&TaskId>,
) -> PlanItem {
    PlanItem {
        key: id.to_string(),
        title: Some(
            view.map(TaskView::title)
                .unwrap_or("Task not loaded")
                .into(),
        ),
        description: view
            .and_then(|v| v.task.description.clone())
            .unwrap_or_default(),
        depends_on: dependencies
            .unwrap_or_default()
            .iter()
            .filter(|id| show.contains(id))
            .map(ToString::to_string)
            .collect(),
        acceptance: None,
        complexity: None,
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn divergence(
    sprint: &Sprint,
    graph: &LiveSprintGraph,
    created: &BTreeMap<String, TaskId>,
) -> Option<String> {
    let version = sprint.materialized_version?;
    let plan = sprint
        .plan
        .iter()
        .chain(sprint.history.iter().flatten())
        .find(|plan| plan.version == version)?;
    if created.is_empty() {
        return None;
    }
    let members: BTreeMap<_, _> = graph.members.iter().map(|m| (&m.task_id, m)).collect();
    let changed = plan
        .items
        .iter()
        .filter(|item| {
            let Some(deps) = created
                .get(&item.key)
                .and_then(|id| members.get(id))
                .and_then(|m| m.dependencies.as_ref())
            else {
                return false;
            };
            let approved: BTreeSet<_> = item
                .depends_on
                .iter()
                .filter_map(|key| created.get(key))
                .collect();
            deps.len() != approved.len() || deps.iter().any(|id| !approved.contains(id))
        })
        .count();
    let outside = graph
        .members
        .iter()
        .filter(|m| m.read_status != LiveMemberRead::Purged && m.approved_plan_key.is_none())
        .count();
    let mut parts = Vec::new();
    if changed > 0 {
        parts.push(format!(
            "Links of {} differ from Plan v{version}",
            plural(changed, "task")
        ));
    }
    if outside == 0 {
        return (!parts.is_empty()).then(|| format!("{}.", parts[0]));
    }
    parts.push(format!(
        "{} not matched to Plan v{version}",
        plural(outside, "task")
    ));
    Some(format!("{}.", parts.join("; ")))
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_:-.".contains(&c))
}

fn valid_graph(graph: &LiveSprintGraph) -> bool {
    if !valid_id(graph.sprint_id.as_str())
        || graph.graph_revision.len() != 64
        || !graph
            .graph_revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || graph.members.len() > 1000
        || graph.priority.len() > 1000
    {
        return false;
    }
    let mut keys = BTreeSet::new();
    if graph.members.iter().any(|row| {
        !valid_id(row.task_id.as_str())
            || !keys.insert(&row.task_id)
            || row.dependencies.as_ref().is_some_and(|deps| {
                deps.len() > 10_000 || deps.iter().any(|id| !valid_id(id.as_str()))
            })
    }) || graph.priority.iter().any(|id| !valid_id(id.as_str()))
    {
        return false;
    }
    let mut next = false;
    graph.order.working.iter().all(|w| {
        valid_id(w.task_id.as_str())
            && w.start_order.as_deref().is_none_or(|s| {
                s == "0"
                    || !s.is_empty() && !s.starts_with('0') && s.bytes().all(|d| d.is_ascii_digit())
            })
    }) && graph.order.not_started.iter().all(|p| {
        let bad_next = p.next && (p.rank.is_none() || std::mem::replace(&mut next, true));
        !bad_next
            && valid_id(p.task_id.as_str())
            && p.rank
                .is_none_or(|rank| (1..=9_007_199_254_740_991).contains(&rank))
            && p.reason
                .as_ref()
                .is_none_or(|s| s.encode_utf16().count() <= 64)
    })
}

pub fn dependent_why<'a>(model: &'a LiveModel, id: &TaskId) -> Option<&'a str> {
    model.why.as_deref().or(match model.members.get(id) {
        None => Some("This task is not in the live graph."),
        Some(member) if !member.editable => {
            Some("Only a saved draft that has not started can change its links.")
        }
        _ => None,
    })
}

pub fn prerequisite_why<'a>(model: &'a LiveModel, id: &TaskId) -> Option<&'a str> {
    model.why.as_deref().or(match model.members.get(id) {
        None => Some("This task is not in the live graph."),
        Some(member) if !member.can_be_predecessor => Some("This task was cancelled, is not confirmed or cannot finish, so nothing can wait for it."),
        _ => None,
    })
}

pub fn link_problem(
    model: &LiveModel,
    dependent: &TaskId,
    prerequisite: &TaskId,
) -> Option<String> {
    if model
        .members
        .get(dependent)
        .and_then(|m| m.dependencies.as_ref())
        .is_some_and(|deps| deps.contains(prerequisite))
    {
        return None;
    }
    dependent_why(model, dependent)
        .or_else(|| prerequisite_why(model, prerequisite))
        .map(str::to_owned)
        .or_else(|| {
            super::plan_graph::dependency_problem(
                &model.items,
                dependent.as_str(),
                prerequisite.as_str(),
            )
        })
}

pub fn link_words(model: &LiveModel, prerequisite: &TaskId, dependent: &TaskId) -> String {
    let named = |id: &TaskId| {
        model
            .items
            .iter()
            .enumerate()
            .find(|(_, item)| item.key == id.as_str())
            .map(|(i, item)| {
                format!(
                    "task {} “{}”",
                    i + 1,
                    item.title.as_deref().unwrap_or("Task not loaded")
                )
            })
            .unwrap_or_else(|| "a task that is no longer in the sprint".into())
    };
    let a = named(dependent);
    let b = named(prerequisite);
    let a = if let Some(tail) = a.strip_prefix('t') {
        format!("T{tail}")
    } else {
        a
    };
    if model
        .members
        .get(dependent)
        .and_then(|m| m.dependencies.as_ref())
        .is_some_and(|deps| deps.contains(prerequisite))
    {
        format!("Remove the link: {a} will no longer wait for {b}.")
    } else {
        format!("Add a link: {a} will wait for {b} to finish first.")
    }
}

pub fn place_words(model: &LiveModel, task: &TaskId) -> Option<String> {
    let order = model.order.as_ref()?;
    let row = order.not_started.iter().find(|row| &row.task_id == task)?;
    if row.next {
        return Some("Next to start".into());
    }
    let n = row.rank?;
    let suffix = if matches!(n % 100, 11..=13) {
        "th"
    } else {
        match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    if order.mode == SprintRunMode::Manual {
        Some(format!("Suggested {n}{suffix} to start"))
    } else {
        Some(format!(
            "{n}{suffix} to start{}",
            if row.conditional {
                ", once the work before it finishes"
            } else {
                ""
            }
        ))
    }
}

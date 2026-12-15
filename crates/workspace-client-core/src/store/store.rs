pub use super::wire::{PlanningFacts, TaskCardFacts};
use super::{
    facts_order::{FactsAuthority, FactsReadOrder},
    live_graph::{GraphDemand, LiveGraphState},
    stable::{history_keys, HistoryChanges},
    wire::{board_rows, task_record, BoardRows},
};
use crate::{
    diff::{ChangeSet, KeyedRows, Notifier},
    model::*,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::Hash,
    sync::Arc,
};
use workspace_protocol::{
    events::{DeltaBatch, DeltaOperation, EntityKind, PublicEntity, StreamKey},
    read::{QueryReply, ReadPage, ReadReply},
    sidebar::Snapshot,
};

pub const PUSH_GAP_MS: u64 = 250;
pub const HIDDEN_PUSH_GAP_MS: u64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreStatus {
    Unread,
    Loading,
    Confirmed,
    Stale,
    Refused(String),
}

impl Default for StoreStatus {
    fn default() -> Self {
        Self::Unread
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreEffect {
    Refresh {
        scope: ReadScope,
        reason: RefreshReason,
    },
    Subscribe(ReadScope),
    ReadLiveGraph(GraphDemand),
    /// A receipt reports a mutation outcome, but never changes board rows.
    Receipt(MutationReceipt),
}

#[derive(Default)]
pub struct StoreChanges {
    pub machines: ChangeSet<MachineId, Machine>,
    pub board: Option<BoardChanges>,
    pub history: Option<(ExecutionKey, HistoryChanges<ConversationRow>)>,
    /// The service replaced this project's histories and sessions, even if the
    /// new board uses the same execution keys.
    pub reset_conversations: Option<ProjectKey>,
    /// A conversation's decision snapshot or its confirmed coverage changed.
    pub decisions_changed: Option<ExecutionKey>,
    /// The installed session when its decisions, workers or decision coverage change,
    /// so a mirror on another thread can show it without reading the store.
    pub session: Option<Arc<TaskSession>>,
    pub effects: Vec<StoreEffect>,
}

impl StoreChanges {
    pub fn rows_changed(&self) -> bool {
        !self.machines.is_empty()
            || self.reset_conversations.is_some()
            || self.decisions_changed.is_some()
            || self.session.is_some()
            || self.board.as_ref().is_some_and(|board| !board.is_empty())
            || self
                .history
                .as_ref()
                .is_some_and(|(_, changes)| !changes.is_empty())
    }
}

pub struct BoardChanges {
    pub project: ProjectKey,
    pub tasks: ChangeSet<TaskId, Task>,
    pub sprints: ChangeSet<SprintId, Sprint>,
    pub overlays: ChangeSet<TaskId, TaskOverlay>,
    /// A presentation input outside the entity rows changed (for example Git or a conflict).
    pub metadata_changed: bool,
}

impl BoardChanges {
    fn new(project: ProjectKey) -> Self {
        Self {
            project,
            tasks: ChangeSet::default(),
            sprints: ChangeSet::default(),
            overlays: ChangeSet::default(),
            metadata_changed: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.metadata_changed
            && self.tasks.is_empty()
            && self.sprints.is_empty()
            && self.overlays.is_empty()
    }

    pub fn notify_tasks(&self, notifier: &mut Notifier<TaskId, Task>) {
        notifier.notify(&self.tasks);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    InvalidScope,
    InvalidRead(&'static str),
    DuplicateKey,
    UnregisteredProject,
}

#[derive(Default)]
pub struct ProjectSnapshot {
    pub project: Option<Arc<Project>>,
    pub tasks: KeyedRows<TaskId, Task>,
    pub sprints: KeyedRows<SprintId, Sprint>,
    pub overlays: KeyedRows<TaskId, TaskOverlay>,
    pub status: StoreStatus,
    project_status: Option<(u64, Arc<ProjectStatus>)>,
    pub repository: Option<Arc<ReadState<RepositorySnapshot>>>,
    pub graphs: BTreeMap<SprintId, LiveGraphState>,
    generation: Option<String>,
    version: Option<Version>,
    cursor: Option<Version>,
    board_order: Option<u64>,
    scope_order: HashMap<TaskId, u64>,
    facts: Option<ProjectFacts>,
    dedicated_repository: Option<(u64, ReadState<RepositorySnapshot>)>,
    archived: HashSet<TaskId>,
    board_acceptances: Option<HashMap<TaskId, Acceptance>>,
    card_facts: HashMap<TaskId, TaskCardFacts>,
    planning_facts: HashMap<SprintId, PlanningFacts>,
    board_has_git: Option<bool>,
    full_facts_order: Option<u64>,
    scoped_facts_orders: HashMap<TaskId, u64>,
    product_board: bool,
    retired_generations: HashSet<String>,
    session_orders: BTreeMap<ExecutionKey, u64>,
    pub(crate) sessions: BTreeMap<ExecutionKey, Arc<TaskSession>>,
    histories: BTreeMap<ExecutionKey, HistoryWindow>,
    sidebar: Option<(u64, Snapshot)>,
    graph_demands: BTreeMap<SprintId, GraphDemand>,
    staged_deltas: Vec<(ReadIdentity, DeltaBatch)>,
}

impl ProjectSnapshot {
    /// Apply the store's execution fence after a mirror reconciles its task rows.
    pub fn prune_obsolete_sessions(&mut self) {
        prune_sessions(self);
    }

    /// Mirror the exact session accepted by the store, including removed decisions.
    pub fn mirror_session(&mut self, session: &Arc<TaskSession>) {
        if self.belongs_to_current_execution(&session.execution) {
            self.sessions
                .insert(session.execution.clone(), session.clone());
        }
    }

    pub fn project_status(&self) -> Option<&Arc<ProjectStatus>> {
        self.project_status.as_ref().map(|(_, facts)| facts)
    }

    pub fn confirmed(&self) -> bool {
        self.status == StoreStatus::Confirmed
            && self
                .project_status()
                .is_none_or(|status| !status.has_issue())
            && self
                .project
                .as_ref()
                .is_some_and(|p| p.activated != Some(false) && p.issue.is_none())
    }

    pub fn is_archived(&self, task: &TaskId) -> bool {
        self.archived.contains(task)
    }

    pub fn card_facts(&self, task: &TaskId) -> Option<&TaskCardFacts> {
        self.card_facts.get(task)
    }

    /// The saved acceptance is available before a task's first hydrated read.
    pub(crate) fn board_acceptance(&self, task: &TaskId) -> Option<&Acceptance> {
        self.board_acceptances.as_ref()?.get(task)
    }

    pub fn planning_facts(&self, sprint: &SprintId) -> Option<&PlanningFacts> {
        self.planning_facts.get(sprint)
    }

    pub fn has_git(&self) -> Option<bool> {
        let read = self.repository.as_deref();
        match read {
            Some(
                ReadState::Confirmed { value }
                | ReadState::Stale {
                    last_confirmed: value,
                },
            )
            | Some(ReadState::Refused {
                last_confirmed: Some(value),
                ..
            }) => Some(value.has_git),
            _ => self.board_has_git,
        }
    }

    pub fn repository_details(&self) -> Option<&ProjectRepository> {
        match self.repository.as_deref()? {
            ReadState::Confirmed { value } => value.details.as_ref(),
            ReadState::Stale { last_confirmed }
            | ReadState::Refused {
                last_confirmed: Some(last_confirmed),
                ..
            } => last_confirmed.details.as_ref(),
            _ => None,
        }
    }

    pub fn session(&self, execution: &ExecutionKey) -> Option<&Arc<TaskSession>> {
        self.sessions.get(execution)
    }

    pub fn history(&self, key: &ExecutionKey) -> Option<&HistoryWindow> {
        self.histories.get(key)
    }

    pub fn sidebar(&self) -> Option<&Snapshot> {
        self.sidebar.as_ref().map(|(_, snapshot)| snapshot)
    }

    pub fn planning_session(
        &self,
        project: &ProjectKey,
        sprint: &Sprint,
    ) -> Option<&Arc<TaskSession>> {
        let task_id = sprint.planning_task_id.as_ref()?;
        let execution_id = self.tasks.get(task_id)?.execution_id.clone()?;
        self.session(&ExecutionKey {
            task: TaskKey {
                project: project.clone(),
                task_id: task_id.clone(),
            },
            execution_id,
        })
    }

    pub fn belongs_to_current_execution(&self, key: &ExecutionKey) -> bool {
        self.tasks
            .get(&key.task.task_id)
            .is_some_and(|t| t.execution_id.as_ref() == Some(&key.execution_id))
    }
}

#[derive(Default)]
pub struct HistoryWindow {
    pub rows: KeyedRows<ConversationKey, ConversationRow>,
    pub high_watermark: Option<Version>,
    pub tail_cursor: Option<String>,
    pub earlier_cursor: Option<String>,
    pub decision_revision: Option<String>,
    pub confirmed_decision_revision: Option<String>,
    positions: HashMap<ConversationKey, Version>,
    first_sequence: Option<Version>,
    order: u64,
    generation: Option<String>,
}

#[derive(Default)]
pub struct StoreSnapshot {
    pub machines: KeyedRows<MachineId, Machine>,
    pub projects: BTreeMap<ProjectKey, ProjectSnapshot>,
}

#[derive(Default)]
pub struct WorkspaceStore {
    snapshot: StoreSnapshot,
    connections: HashMap<MachineId, (u64, u64)>,
    registry: HashMap<MachineId, BTreeSet<ProjectId>>,
    registry_orders: HashMap<MachineId, u64>,
    capability_orders: HashMap<MachineId, u64>,
    overview_orders: HashMap<MachineId, u64>,
    facts_order: FactsReadOrder,
    demands: HashMap<ReadScope, Demand>,
}

#[derive(Default)]
struct Demand {
    reading: bool,
    queued: bool,
    last_push: Option<u64>,
    subscribed: bool,
}

impl WorkspaceStore {
    pub fn snapshot(&self) -> &StoreSnapshot {
        &self.snapshot
    }

    /// The project list binds native board replies, which carry IDs but no
    /// registered display name/repository. Retain the last confirmed board
    /// for projects that remain in the registry.
    pub fn register_projects(
        &mut self,
        machine: &MachineId,
        projects: Vec<Project>,
    ) -> Result<ChangeSet<ProjectKey, Project>, StoreError> {
        if projects.iter().any(|p| &p.machine_id != machine) {
            return Err(StoreError::InvalidScope);
        }
        check_unique(projects.iter().map(|p| &p.id))?;
        let keep: BTreeSet<_> = projects.iter().map(|p| p.id.clone()).collect();
        let mut rows = KeyedRows::default();
        rows.reconcile_shared(self.snapshot.projects.iter().filter_map(|(key, p)| {
            (&key.machine_id == machine)
                .then(|| Some((key.clone(), p.project.as_ref()?.clone())))
                .flatten()
        }))
        .expect("unique registry keys");
        let mut next: Vec<_> = projects
            .into_iter()
            .map(|project| {
                (
                    ProjectKey {
                        machine_id: machine.clone(),
                        project_id: project.id.clone(),
                    },
                    project,
                )
            })
            .collect();
        next.sort_by(|a, b| a.0.cmp(&b.0));
        let changes = rows.reconcile(next).expect("validated project keys");
        self.snapshot.projects.retain(|key, _| {
            let removed = &key.machine_id == machine && !keep.contains(&key.project_id);
            if removed {
                self.facts_order.forget(key);
            }
            !removed
        });
        self.demands.retain(|scope, _| {
            project_of(scope)
                .is_none_or(|key| &key.machine_id != machine || keep.contains(&key.project_id))
        });
        for (key, row) in rows.rows() {
            let previous = self.snapshot.projects.entry(key.clone()).or_default();
            if previous
                .project
                .as_ref()
                .is_some_and(|p| p.repository != row.repository)
            {
                *previous = ProjectSnapshot::default();
                self.facts_order.forget(key);
            }
            previous.project = Some(row.clone());
        }
        self.registry.insert(machine.clone(), keep);
        Ok(changes)
    }

    /// Accept a registered project list only from its bound connection and
    /// request order. The unbound variant supports a trusted seeded snapshot.
    pub fn apply_registry(
        &mut self,
        read: &ReadIdentity,
        projects: Vec<Project>,
    ) -> Result<ChangeSet<ProjectKey, Project>, StoreError> {
        let ReadScope::Machine(machine) = &read.scope else {
            return Err(StoreError::InvalidScope);
        };
        if !self.accept_connection(&read.scope, read.connection_generation)
            || self
                .registry_orders
                .get(machine)
                .is_some_and(|&installed| read.order < installed)
        {
            return Ok(ChangeSet::default());
        }
        let changes = self.register_projects(machine, projects)?;
        self.registry_orders.insert(machine.clone(), read.order);
        Ok(changes)
    }

    pub fn set_connection(
        &mut self,
        machine: &MachineId,
        generation: u64,
        connection: ConnectionInfo,
    ) -> ChangeSet<MachineId, Machine> {
        if !self.set_connection_generation(machine, generation) {
            return ChangeSet::default();
        }
        let Some(row) = self.snapshot.machines.get(machine) else {
            return ChangeSet::default();
        };
        let mut next = (**row).clone();
        if next.connection.state == ConnectionState::Connected
            && connection.state != ConnectionState::Connected
        {
            next.capabilities = None;
        }
        next.connection = connection;
        if next.connection.state != ConnectionState::Connected {
            for (key, project) in &mut self.snapshot.projects {
                if &key.machine_id == machine && project.status == StoreStatus::Confirmed {
                    project.status = StoreStatus::Stale;
                }
            }
        }
        self.install_machine(next)
    }

    pub fn apply_capabilities(
        &mut self,
        read: &ReadIdentity,
        capabilities: Capabilities,
    ) -> Result<ChangeSet<MachineId, Machine>, StoreError> {
        let ReadScope::Machine(machine) = &read.scope else {
            return Err(StoreError::InvalidScope);
        };
        if !self.accept_connection(&read.scope, read.connection_generation)
            || self
                .capability_orders
                .get(machine)
                .is_some_and(|&order| order > read.order)
        {
            return Ok(ChangeSet::default());
        }
        let Some(row) = self.snapshot.machines.get(machine) else {
            return Ok(ChangeSet::default());
        };
        let mut next = (**row).clone();
        next.capabilities = Some(capabilities);
        self.capability_orders.insert(machine.clone(), read.order);
        Ok(self.install_machine(next))
    }

    pub fn apply_machine_overview(
        &mut self,
        read: &ReadIdentity,
        overview: MachineOverview,
    ) -> Result<ChangeSet<MachineId, Machine>, StoreError> {
        let ReadScope::Machine(machine) = &read.scope else {
            return Err(StoreError::InvalidScope);
        };
        if !self.accept_connection(&read.scope, read.connection_generation)
            || self
                .overview_orders
                .get(machine)
                .is_some_and(|&old| read.order < old)
        {
            return Ok(ChangeSet::default());
        }
        let Some(held) = self.snapshot.machines.get(machine) else {
            return Ok(ChangeSet::default());
        };
        let mut next = held.as_ref().clone();
        next.name = overview.name;
        let mut facts = overview.facts;
        if facts.last_confirmed_at.is_none() {
            facts.last_confirmed_at = held
                .facts
                .as_ref()
                .and_then(|f| f.last_confirmed_at.clone());
        }
        next.facts = Some(facts);
        self.overview_orders.insert(machine.clone(), read.order);
        Ok(self.install_machine(next))
    }

    fn install_machine(&mut self, machine: Machine) -> ChangeSet<MachineId, Machine> {
        let mut rows = self.snapshot.machines.rows().to_vec();
        let id = machine.id.clone();
        let machine = Arc::new(machine);
        if let Some((_, held)) = rows.iter_mut().find(|(key, _)| key == &id) {
            *held = machine;
        } else {
            rows.push((id, machine));
        }
        self.snapshot
            .machines
            .reconcile_shared(rows)
            .expect("unique machine keys")
    }

    /// Fence in-flight work before accepting any new peer responses. Keep the
    /// display rows, but do not use the old generation as mutation authority.
    pub fn set_connection_generation(&mut self, machine: &MachineId, generation: u64) -> bool {
        if let Some((old, _)) = self.connections.get(machine) {
            if generation <= *old {
                return generation == *old;
            }
        }
        self.connections.insert(machine.clone(), (generation, 0));
        self.registry_orders.remove(machine);
        self.capability_orders.remove(machine);
        self.overview_orders.remove(machine);
        for (key, project) in &mut self.snapshot.projects {
            if &key.machine_id == machine {
                project.project_status = None;
                project.status = if project.version.is_some() {
                    StoreStatus::Stale
                } else {
                    StoreStatus::Unread
                };
                project.version = None;
                project.generation = None;
                project.cursor = None;
                project.board_order = None;
                project.scope_order.clear();
                project.session_orders.clear();
                project.sessions.clear();
                // Retain display rows, but require a fresh decision page before
                // claiming coverage for a session on the new connection.
                for history in project.histories.values_mut() {
                    history.confirmed_decision_revision = None;
                }
                project.retired_generations.clear();
                project.full_facts_order = None;
                project.scoped_facts_orders.clear();
                project.product_board = false;
                project.sidebar = None;
                project.graph_demands.clear();
                for graph in project.graphs.values_mut() {
                    graph.mark_stale();
                }
                project.staged_deltas.clear();
                self.facts_order.forget(key);
            }
        }
        self.demands.retain(|scope, _| machine_of(scope) != machine);
        true
    }

    /// Demand, not construction, starts subscriptions and reads.
    pub fn demand(&mut self, scope: ReadScope) -> Vec<StoreEffect> {
        let state = self.demands.entry(scope.clone()).or_default();
        let mut effects = Vec::new();
        if !state.subscribed {
            state.subscribed = true;
            effects.push(StoreEffect::Subscribe(scope.clone()));
        }
        if !state.reading {
            state.reading = true;
            state.queued = false;
            if let ReadScope::Project(project) = &scope {
                if let Some(snapshot) = self.snapshot.projects.get_mut(project) {
                    if snapshot.status == StoreStatus::Unread {
                        snapshot.status = StoreStatus::Loading;
                    }
                }
            }
            effects.push(StoreEffect::Refresh {
                scope,
                reason: RefreshReason::Invalidated,
            });
        }
        effects
    }

    pub fn finish_read(&mut self, scope: &ReadScope, result: Result<(), String>) {
        if let Some(state) = self.demands.get_mut(scope) {
            state.reading = false;
        }
        let Some(key) = project_of(scope) else { return };
        if !matches!(scope, ReadScope::Project(_)) {
            return;
        }
        if let Some(project) = self.snapshot.projects.get_mut(key) {
            if let Err(reason) = result {
                project.status = StoreStatus::Refused(reason);
            }
        }
    }

    pub fn pushes_due(&mut self, now_ms: u64, visible: bool) -> Vec<StoreEffect> {
        let gap = if visible {
            PUSH_GAP_MS
        } else {
            HIDDEN_PUSH_GAP_MS
        };
        let mut effects = Vec::new();
        for (scope, state) in &mut self.demands {
            if state.queued
                && !state.reading
                && state
                    .last_push
                    .is_none_or(|at| now_ms.saturating_sub(at) >= gap)
            {
                state.queued = false;
                state.reading = true;
                state.last_push = Some(now_ms);
                effects.push(StoreEffect::Refresh {
                    scope: scope.clone(),
                    reason: RefreshReason::Invalidated,
                });
            }
        }
        effects
    }

    pub fn request_live_graph(&mut self, demand: GraphDemand) -> Option<StoreEffect> {
        let key = &demand.sprint;
        let scope = self.snapshot.projects.get_mut(&key.project)?;
        let sprint = scope.sprints.get(&key.sprint_id)?;
        if sprint.planning != SprintPlanning::Created
            || sprint.archived_at.is_some()
            || scope
                .graph_demands
                .get(&key.sprint_id)
                .is_some_and(|held| held.key == demand.key)
        {
            return None;
        }
        scope
            .graph_demands
            .insert(key.sprint_id.clone(), demand.clone());
        scope
            .graphs
            .entry(key.sprint_id.clone())
            .or_default()
            .loading();
        Some(StoreEffect::ReadLiveGraph(demand))
    }

    /// Bind the actual client read order to its demand before installing a
    /// reply. A newer topology can replace the demand while the old read runs.
    pub fn bind_live_graph_request(
        &mut self,
        demand: &mut GraphDemand,
        read: &ReadIdentity,
    ) -> bool {
        if read.scope != ReadScope::Project(demand.sprint.project.clone())
            || !self.accept_connection(&read.scope, read.connection_generation)
        {
            return false;
        }
        let Some(project) = self.snapshot.projects.get_mut(&demand.sprint.project) else {
            return false;
        };
        if !current_generation(project, read) {
            return false;
        }
        let Some(held) = project.graph_demands.get_mut(&demand.sprint.sprint_id) else {
            return false;
        };
        if held != demand {
            return false;
        }
        held.order = read.order;
        demand.order = read.order;
        true
    }

    pub fn refuse_live_graph(&mut self, demand: &GraphDemand, unsupported: bool, message: String) {
        if let Some(project) = self.snapshot.projects.get_mut(&demand.sprint.project) {
            if project.graph_demands.get(&demand.sprint.sprint_id) == Some(demand) {
                project
                    .graphs
                    .entry(demand.sprint.sprint_id.clone())
                    .or_default()
                    .refuse(unsupported, message);
                project.graph_demands.remove(&demand.sprint.sprint_id);
            }
        }
    }

    /// Status describes availability, independently of the registered project and its latest board.
    pub fn apply_project_status(
        &mut self,
        read: &ReadIdentity,
        status: ProjectStatus,
    ) -> Result<bool, StoreError> {
        let ReadScope::Project(key) = &read.scope else {
            return Err(StoreError::InvalidScope);
        };
        if !self.accept_connection(&read.scope, read.connection_generation) {
            return Ok(false);
        }
        let project = self.project_mut(key)?;
        if let Some((order, held)) = &mut project.project_status {
            if read.order < *order {
                return Ok(false);
            }
            *order = read.order;
            if held.as_ref() == &status {
                return Ok(false);
            }
        }
        project.project_status = Some((read.order, Arc::new(status)));
        Ok(true)
    }

    /// A separate, newer Git read stays over saved board/facts responses.
    pub fn apply_repository(
        &mut self,
        read: ReadIdentity,
        repository: ReadState<RepositorySnapshot>,
    ) -> Result<bool, StoreError> {
        let ReadScope::Project(key) = &read.scope else {
            return Err(StoreError::InvalidScope);
        };
        let key = key.clone();
        if !self.accept_connection(&read.scope, read.connection_generation) {
            return Ok(false);
        }
        let project = self.project_mut(&key)?;
        if !current_generation(project, &read)
            || project
                .dedicated_repository
                .as_ref()
                .is_some_and(|(order, _)| read.order < *order)
        {
            return Ok(false);
        }
        project.dedicated_repository = Some((read.order, repository.clone()));
        Ok(replace_shared(&mut project.repository, repository))
    }

    /// A machine subscription covers all registered boards. Its consumer coalesces
    /// refreshes itself, so no additional per-project demand or stream is needed.
    pub fn apply_board_push(&mut self, input: StoreInput) -> Result<StoreChanges, StoreError> {
        if let StoreInput::Invalidate {
            scope,
            connection_generation,
            reason,
        } = input
        {
            let mut changes = StoreChanges::default();
            if self.accept_connection(&scope, connection_generation)
                && reason != RefreshReason::Reconnected
            {
                changes.effects.push(StoreEffect::Refresh { scope, reason });
            }
            return Ok(changes);
        }
        self.apply(input)
    }

    pub fn apply(&mut self, input: StoreInput) -> Result<StoreChanges, StoreError> {
        let mut changes = StoreChanges::default();
        match input {
            StoreInput::Invalidate {
                scope,
                connection_generation,
                reason,
            } => {
                if self.accept_connection(&scope, connection_generation) {
                    if reason == RefreshReason::Invalidated {
                        if let Some(demand) = self.demands.get_mut(&scope) {
                            demand.queued = true;
                        }
                    } else {
                        changes.effects.push(StoreEffect::Refresh { scope, reason });
                    }
                }
            }
            StoreInput::Machine { read, machine } => {
                if read.scope != ReadScope::Machine(machine.id.clone()) {
                    return Err(StoreError::InvalidScope);
                }
                if self.accept_connection(&read.scope, read.connection_generation) {
                    let clock = self
                        .connections
                        .get_mut(&machine.id)
                        .expect("accepted connection");
                    if read.order >= clock.1 {
                        clock.1 = read.order;
                        changes.machines = self.install_machine(*machine);
                    }
                }
            }
            StoreInput::Projection { read, update } => {
                if !self.accept_connection(&read.scope, read.connection_generation) {
                    return Ok(changes);
                }
                let key = project_of(&read.scope)
                    .ok_or(StoreError::InvalidScope)?
                    .clone();
                changes = self.apply_projection(&key, read, *update)?;
            }
            StoreInput::Facts(update) => {
                let read = update.read;
                if !self.accept_connection(&read.scope, read.connection_generation) {
                    return Ok(changes);
                }
                let key = project_of(&read.scope)
                    .ok_or(StoreError::InvalidScope)?
                    .clone();
                self.require_registered(&key)?;
                let project = self.snapshot.projects.entry(key.clone()).or_default();
                if !current_generation(project, &read) {
                    return Ok(changes);
                }
                match &read.scope {
                    ReadScope::Execution(execution) => {
                        if !project.belongs_to_current_execution(execution) {
                            return Ok(changes);
                        }
                    }
                    _ if update.workers.is_some() || update.plan.is_some() => {
                        return Err(StoreError::InvalidScope);
                    }
                    _ => {}
                }
                if let Some(installed) =
                    self.facts_order
                        .install(project.facts.as_ref(), &read, update.facts)
                {
                    let mut board = BoardChanges::new(key);
                    if installed.authority == FactsAuthority::Project {
                        project.full_facts_order = Some(read.order);
                        project
                            .scoped_facts_orders
                            .retain(|_, order| *order > read.order);
                        let repository = project.dedicated_repository.as_ref().map_or_else(
                            || installed.aggregate.repository.clone(),
                            |(_, repo)| repo.clone(),
                        );
                        board.metadata_changed =
                            replace_shared(&mut project.repository, repository);
                    } else {
                        let task = match &installed.authority {
                            FactsAuthority::Task(key) => &key.task_id,
                            FactsAuthority::Execution(key) => &key.task.task_id,
                            FactsAuthority::Project => unreachable!(),
                        };
                        project.scoped_facts_orders.insert(task.clone(), read.order);
                    }
                    project.facts = Some(installed.aggregate);
                    if project.board_order.is_some()
                        && (project.product_board || project.full_facts_order.is_some())
                        && project.status != StoreStatus::Stale
                    {
                        project.status = StoreStatus::Confirmed;
                    }
                    board.overlays = reconcile_overlays(project);
                    changes.board = Some(board);
                    if let (ReadScope::Execution(execution), Some(workers)) =
                        (&read.scope, update.workers)
                    {
                        let session = session_for_update(project, execution);
                        if session.workers != workers || session.plan != update.plan {
                            let mut session = session;
                            session.workers = workers;
                            session.plan = update.plan;
                            let session = Arc::new(session);
                            project.sessions.insert(execution.clone(), session.clone());
                            changes.session = Some(session);
                        }
                    }
                }
            }
            StoreInput::Conversation(update) => {
                if !self.accept_connection(&update.read.scope, update.read.connection_generation) {
                    return Ok(changes);
                }
                let ReadScope::Execution(key) = update.read.scope.clone() else {
                    return Err(StoreError::InvalidScope);
                };
                let project = self.project_mut(&key.task.project)?;
                if current_generation(project, &update.read)
                    && project.belongs_to_current_execution(&key)
                {
                    let forward = project.histories.get(&key).is_none_or(|held| {
                        update.read.order >= held.order
                            && held
                                .high_watermark
                                .is_none_or(|old| update.page.high_watermark >= old)
                            && update
                                .page
                                .items
                                .iter()
                                .map(|row| row.sequence)
                                .min()
                                .zip(held.first_sequence)
                                .is_none_or(|(first, old)| first >= old)
                    });
                    let revision = update.page.decision_revision.clone();
                    changes.history =
                        install_history(project, key.clone(), update.read.clone(), update.page)?;
                    if forward
                        && install_decisions(
                            project,
                            &key,
                            update.read.order,
                            revision,
                            update.decisions,
                        )
                    {
                        changes.session = project.sessions.get(&key).cloned();
                        changes.decisions_changed = Some(key);
                    }
                }
            }
            StoreInput::Decisions {
                read,
                revision,
                history_revision,
                decisions,
            } => {
                if !self.accept_connection(&read.scope, read.connection_generation) {
                    return Ok(changes);
                }
                let ReadScope::Execution(key) = &read.scope else {
                    return Err(StoreError::InvalidScope);
                };
                let project = self.project_mut(&key.task.project)?;
                let generation_has_cursor = project
                    .histories
                    .get(key)
                    .and_then(|history| history.decision_revision.as_ref());
                if current_generation(project, &read)
                    && project.belongs_to_current_execution(key)
                    && history_revision.as_ref().is_none_or(|revision| {
                        generation_has_cursor.is_none_or(|held| held == revision)
                    })
                    && install_decisions(project, key, read.order, Some(revision), Some(decisions))
                {
                    changes.session = project.sessions.get(key).cloned();
                    changes.decisions_changed = Some(key.clone());
                }
            }
            StoreInput::Sidebar { read, snapshot } => {
                if !snapshot.valid() {
                    return Err(StoreError::InvalidRead("invalid_sidebar_snapshot"));
                }
                if !self.accept_connection(&read.scope, read.connection_generation) {
                    return Ok(changes);
                }
                let ReadScope::Project(key) = read.scope.clone() else {
                    return Err(StoreError::InvalidScope);
                };
                let project = self.project_mut(&key)?;
                if current_generation(project, &read)
                    && project
                        .sidebar
                        .as_ref()
                        .is_none_or(|(order, _)| *order <= read.order)
                {
                    project.sidebar = Some((read.order, snapshot));
                }
            }
            StoreInput::Resync { read, notice } => {
                if !self.accept_connection(&read.scope, read.connection_generation) {
                    return Ok(changes);
                }
                let ReadScope::Project(key) = read.scope.clone() else {
                    return Err(StoreError::InvalidScope);
                };
                if !matches!(notice.stream_key, StreamKey::Project { project_id } if project_id == key.project_id.as_str())
                    || read
                        .service_generation
                        .as_ref()
                        .is_some_and(|g| *g != notice.generation)
                {
                    return Err(StoreError::InvalidScope);
                }
                let project = self.project_mut(&key)?;
                if project.retired_generations.contains(&notice.generation)
                    || project.board_order.is_some_and(|order| read.order < order)
                {
                    return Ok(changes);
                }
                project.status = StoreStatus::Stale;
                project.cursor = None;
                project.staged_deltas.clear();
                changes.effects.push(StoreEffect::Refresh {
                    scope: read.scope,
                    reason: RefreshReason::ResyncRequired,
                });
            }
            StoreInput::Receipt { read, receipt } => {
                if self.accept_connection(&read.scope, read.connection_generation) {
                    changes.effects.push(StoreEffect::Receipt(receipt));
                }
            }
        }
        Ok(changes)
    }

    fn apply_projection(
        &mut self,
        key: &ProjectKey,
        mut read: ReadIdentity,
        update: ProjectionUpdate,
    ) -> Result<StoreChanges, StoreError> {
        let reading = self.demands.get(&read.scope).is_some_and(|d| d.reading);
        let project = self.project_mut(key)?;
        let previous_generation = project.generation.clone();
        let mut changes = StoreChanges::default();
        let mut board = BoardChanges::new(key.clone());
        match update {
            ProjectionUpdate::Project(slice) => {
                if read.scope != ReadScope::Project(key.clone())
                    || slice.project.id != key.project_id
                    || slice.project.machine_id != key.machine_id
                {
                    return Err(StoreError::InvalidScope);
                }
                if !board_eligible(project, &read) {
                    return Ok(changes);
                }
                validate_rows(key, &slice.tasks, &slice.sprints)?;
                if project
                    .project
                    .as_ref()
                    .is_some_and(|held| held.repository != slice.project.repository)
                {
                    return Err(StoreError::InvalidScope);
                }
                board.metadata_changed = replace_shared(&mut project.project, slice.project);
                install_board(project, &read, slice.tasks, Some(slice.sprints), &mut board);
            }
            ProjectionUpdate::Board(snapshot) => {
                if read.scope != ReadScope::Project(key.clone()) {
                    return Err(StoreError::InvalidScope);
                }
                bind_native(key, &mut read, &snapshot.projection)?;
                if !board_eligible(project, &read) {
                    return Ok(changes);
                }
                let registration = project
                    .project
                    .as_ref()
                    .ok_or(StoreError::UnregisteredProject)?;
                let BoardRows {
                    tasks,
                    sprints,
                    archived,
                    acceptances,
                    cards,
                    planning,
                    has_git,
                } = board_rows(registration, snapshot).map_err(StoreError::InvalidRead)?;
                validate_rows(key, &tasks, &sprints)?;
                board.metadata_changed = project.archived != archived
                    || project.card_facts != cards
                    || project.planning_facts != planning
                    || project.board_has_git != has_git;
                project.archived = archived;
                project.board_acceptances = Some(acceptances);
                project.card_facts = cards;
                project.planning_facts = planning;
                project.board_has_git = has_git;
                install_board(project, &read, tasks, Some(sprints), &mut board);
            }
            ProjectionUpdate::Native(reply) => {
                bind_native(key, &mut read, &reply)?;
                reply.validate().map_err(StoreError::InvalidRead)?;
                match reply.data {
                    QueryReply::Board(page)
                        if read.scope == ReadScope::Project(key.clone())
                            && page.next_cursor.is_none()
                            && page.high_watermark == reply.high_watermark =>
                    {
                        if !board_eligible(project, &read) {
                            return Ok(changes);
                        }
                        let registration = project
                            .project
                            .as_ref()
                            .ok_or(StoreError::UnregisteredProject)?;
                        // A bare native board cannot confirm product membership.
                        // Existing saved fields stay attached to matching tasks.
                        let tasks: Vec<_> = page
                            .items
                            .into_iter()
                            .map(|row| merge_native(registration, project, row))
                            .collect();
                        validate_rows(key, &tasks, &[])?;
                        install_board(project, &read, tasks, None, &mut board);
                    }
                    QueryReply::Task(row) | QueryReply::State(row) => {
                        check_task_scope(&read.scope, &row.task_id, row.execution_id.as_deref())?;
                        if !current_generation(project, &read) {
                            return Ok(changes);
                        }
                        if let (Some(registration), Some(old)) = (
                            &project.project,
                            project.tasks.get(&TaskId::from(row.task_id.as_str())),
                        ) {
                            if !scope_eligible(project, &old.id, &read)
                                || old
                                    .source_version
                                    .is_some_and(|version| version > row.version)
                            {
                                return Ok(changes);
                            }
                            let task = merge_native(registration, project, row);
                            project.scope_order.insert(task.id.clone(), read.order);
                            board.tasks = replace_task(project, task);
                            board.overlays = reconcile_overlays(project);
                        }
                    }
                    QueryReply::TaskDescription(detail) => {
                        check_task_scope(&read.scope, &detail.task_id, None)?;
                        if !current_generation(project, &read) {
                            return Ok(changes);
                        }
                        if let Some(old) = project.tasks.get(&TaskId::from(detail.task_id)) {
                            if !scope_eligible(project, &old.id, &read)
                                || old.source_version != Some(detail.version)
                            {
                                return Ok(changes);
                            }
                            let mut task = (**old).clone();
                            task.description = Some(detail.description);
                            // This is a detail enrichment; it does not change board title or status.
                            project.scope_order.insert(task.id.clone(), read.order);
                            board.tasks = replace_task(project, task);
                        }
                    }
                    QueryReply::History(page) => {
                        let ReadScope::Execution(execution) = read.scope.clone() else {
                            return Err(StoreError::InvalidScope);
                        };
                        if current_generation(project, &read)
                            && project.belongs_to_current_execution(&execution)
                        {
                            changes.history = install_history(project, execution, read, page)?;
                        }
                        return Ok(changes);
                    }
                    _ => return Err(StoreError::InvalidRead("incomplete_board")),
                }
            }
            ProjectionUpdate::Delta(delta) => {
                if read.scope != ReadScope::Project(key.clone()) {
                    return Err(StoreError::InvalidScope);
                }
                delta.validate().map_err(StoreError::InvalidRead)?;
                if !matches!(&delta.stream_key, StreamKey::Project { project_id } if project_id == key.project_id.as_str())
                    || read
                        .service_generation
                        .as_ref()
                        .is_some_and(|g| g != &delta.generation)
                {
                    return Err(StoreError::InvalidScope);
                }
                if reading {
                    if project.staged_deltas.len() < 64 {
                        project.staged_deltas.push((read, delta));
                    } else {
                        project.staged_deltas.clear();
                        project.status = StoreStatus::Stale;
                        project.cursor = None;
                        changes.effects.push(StoreEffect::Refresh {
                            scope: read.scope,
                            reason: RefreshReason::ResyncRequired,
                        });
                    }
                    return Ok(changes);
                }
                if let Some(delta_changes) = install_delta(project, &read, delta) {
                    board.tasks = delta_changes;
                    board.overlays = reconcile_overlays(project);
                } else {
                    changes.effects.push(StoreEffect::Refresh {
                        scope: read.scope,
                        reason: RefreshReason::ResyncRequired,
                    });
                }
                changes.board = Some(board);
                return Ok(changes);
            }
            ProjectionUpdate::LiveSprintGraph(graph) => {
                if read.scope != ReadScope::Project(key.clone()) {
                    return Err(StoreError::InvalidScope);
                }
                if !current_generation(project, &read) {
                    return Ok(changes);
                }
                let Some(demand) = project.graph_demands.get(&graph.sprint_id) else {
                    return Ok(changes);
                };
                if read.order != demand.order {
                    return Ok(changes);
                }
                project
                    .graphs
                    .entry(graph.sprint_id.clone())
                    .or_default()
                    .install(graph);
                return Ok(changes);
            }
        }
        if previous_generation.is_some() && previous_generation != project.generation {
            self.facts_order.forget(key);
            changes.reset_conversations = Some(key.clone());
        }
        changes.board = Some(board);
        Ok(changes)
    }

    /// Drain delta frames after the coherent board is published. Each result
    /// carries indices relative to the preceding result, in delivery order.
    pub fn drain_staged_deltas(
        &mut self,
        project: &ProjectKey,
    ) -> Vec<Result<StoreChanges, StoreError>> {
        let scope = ReadScope::Project(project.clone());
        if let Some(state) = self.demands.get_mut(&scope) {
            state.reading = false;
        }
        let staged = self
            .snapshot
            .projects
            .get_mut(project)
            .map(|row| std::mem::take(&mut row.staged_deltas))
            .unwrap_or_default();
        staged
            .into_iter()
            .map(|(read, delta)| {
                self.apply_projection(project, read, ProjectionUpdate::Delta(delta))
            })
            .collect()
    }

    /// Install normalized worker/decision facts only for the current execution.
    /// Session text changes do not replace unrelated cards.
    pub fn apply_session(
        &mut self,
        read: &ReadIdentity,
        session: TaskSession,
    ) -> Result<bool, StoreError> {
        if read.scope != ReadScope::Execution(session.execution.clone()) {
            return Err(StoreError::InvalidScope);
        }
        if !self.accept_connection(&read.scope, read.connection_generation) {
            return Ok(false);
        }
        let project = self.project_mut(&session.execution.task.project)?;
        if !current_generation(project, read)
            || !project.belongs_to_current_execution(&session.execution)
            || project
                .session_orders
                .get(&session.execution)
                .is_some_and(|&order| order > read.order)
        {
            return Ok(false);
        }
        let key = session.execution.clone();
        project.session_orders.insert(key.clone(), read.order);
        if project
            .sessions
            .get(&key)
            .is_some_and(|old| old.as_ref() == &session)
        {
            return Ok(false);
        }
        project.sessions.insert(key, Arc::new(session));
        Ok(true)
    }

    fn accept_connection(&mut self, scope: &ReadScope, generation: u64) -> bool {
        let machine = machine_of(scope);
        if let Some(&(held, _)) = self.connections.get(machine) {
            return generation == held;
        }
        self.connections.insert(machine.clone(), (generation, 0));
        true
    }

    fn require_registered(&self, key: &ProjectKey) -> Result<(), StoreError> {
        if self
            .registry
            .get(&key.machine_id)
            .is_some_and(|ids| !ids.contains(&key.project_id))
        {
            return Err(StoreError::UnregisteredProject);
        }
        Ok(())
    }

    fn project_mut(&mut self, key: &ProjectKey) -> Result<&mut ProjectSnapshot, StoreError> {
        self.require_registered(key)?;
        Ok(self.snapshot.projects.entry(key.clone()).or_default())
    }
}

fn project_of(scope: &ReadScope) -> Option<&ProjectKey> {
    match scope {
        ReadScope::Machine(_) => None,
        ReadScope::Project(key) => Some(key),
        ReadScope::Task(key) => Some(&key.project),
        ReadScope::Execution(key) => Some(&key.task.project),
    }
}

fn machine_of(scope: &ReadScope) -> &MachineId {
    match scope {
        ReadScope::Machine(id) => id,
        _ => &project_of(scope).expect("non-machine scope").machine_id,
    }
}

fn current_generation(project: &ProjectSnapshot, read: &ReadIdentity) -> bool {
    project
        .generation
        .as_ref()
        .zip(read.service_generation.as_ref())
        .is_none_or(|(a, b)| a == b)
}

fn board_eligible(project: &ProjectSnapshot, read: &ReadIdentity) -> bool {
    if project.board_order.is_some_and(|order| read.order < order)
        || read
            .service_generation
            .as_ref()
            .is_some_and(|g| project.retired_generations.contains(g))
    {
        return false;
    }
    !current_generation(project, read)
        || (project
            .version
            .zip(read.version)
            .is_none_or(|(old, new)| old <= new)
            && project
                .cursor
                .zip(read.high_watermark)
                .is_none_or(|(old, new)| old <= new))
}

fn scope_eligible(project: &ProjectSnapshot, task: &TaskId, read: &ReadIdentity) -> bool {
    project
        .scope_order
        .get(task)
        .is_none_or(|old| read.order >= *old)
        && project.board_order.is_none_or(|old| read.order >= old)
}

fn bind_native(
    key: &ProjectKey,
    read: &mut ReadIdentity,
    reply: &ReadReply,
) -> Result<(), StoreError> {
    if reply.project_id != key.project_id.as_str()
        || read
            .service_generation
            .as_ref()
            .is_some_and(|generation| generation != &reply.generation)
        || read.version.is_some_and(|version| version != reply.version)
        || read
            .high_watermark
            .is_some_and(|version| version != reply.high_watermark)
    {
        return Err(StoreError::InvalidRead("foreign_native_reply"));
    }
    read.service_generation = Some(reply.generation.clone());
    read.version = Some(reply.version);
    read.high_watermark = Some(reply.high_watermark);
    Ok(())
}

fn check_task_scope(
    scope: &ReadScope,
    task: &str,
    execution: Option<&str>,
) -> Result<(), StoreError> {
    let fits = match scope {
        ReadScope::Task(key) => key.task_id.as_str() == task,
        ReadScope::Execution(key) => {
            key.task.task_id.as_str() == task && execution == Some(key.execution_id.as_str())
        }
        _ => false,
    };
    if fits {
        Ok(())
    } else {
        Err(StoreError::InvalidScope)
    }
}

fn check_unique<T: Eq + Hash>(items: impl IntoIterator<Item = T>) -> Result<(), StoreError> {
    let mut keys = HashSet::new();
    if items.into_iter().all(|key| keys.insert(key)) {
        Ok(())
    } else {
        Err(StoreError::DuplicateKey)
    }
}

fn validate_rows(key: &ProjectKey, tasks: &[Task], sprints: &[Sprint]) -> Result<(), StoreError> {
    if tasks.iter().any(|t| t.project_id != key.project_id)
        || sprints.iter().any(|s| s.project_id != key.project_id)
    {
        return Err(StoreError::InvalidScope);
    }
    check_unique(tasks.iter().map(|t| &t.id))?;
    check_unique(sprints.iter().map(|s| &s.id))
}

fn replace_shared<T: PartialEq>(current: &mut Option<Arc<T>>, value: T) -> bool {
    if current.as_deref() == Some(&value) {
        false
    } else {
        *current = Some(Arc::new(value));
        true
    }
}

fn install_board(
    project: &mut ProjectSnapshot,
    read: &ReadIdentity,
    tasks: Vec<Task>,
    sprints: Option<Vec<Sprint>>,
    changes: &mut BoardChanges,
) {
    if !current_generation(project, read) {
        if let Some(old) = project.generation.take() {
            project.retired_generations.insert(old);
        }
        project.version = None;
        project.cursor = None;
        project.full_facts_order = None;
        project.scoped_facts_orders.clear();
        project.product_board = false;
        project.facts = None;
        project.sessions.clear();
        project.session_orders.clear();
        project.histories.clear();
        project.scope_order.clear();
        project.graphs.clear();
        project.graph_demands.clear();
        project.sidebar = None;
    }
    if read.service_generation.is_some() {
        project.generation.clone_from(&read.service_generation);
    }
    project.version = read.version.or(project.version);
    project.cursor = read.high_watermark.or(project.cursor);
    project.board_order = Some(read.order);
    // Hydrated text at the same entity version remains available across a thin board read.
    changes.tasks = project
        .tasks
        .reconcile(
            tasks
                .into_iter()
                .map(|mut task| {
                    if let Some(old) = project.tasks.get(&task.id) {
                        if task.source_version.is_some()
                            && task.source_version == old.source_version
                        {
                            task.description = task.description.or_else(|| old.description.clone());
                        }
                    }
                    (task.id.clone(), task)
                })
                .collect::<Vec<_>>(),
        )
        .expect("validated task keys");
    prune_sessions(project);
    if let Some(sprints) = sprints {
        project.product_board = true;
        changes.sprints = project
            .sprints
            .reconcile(
                sprints
                    .into_iter()
                    .map(|sprint| (sprint.id.clone(), sprint)),
            )
            .expect("validated sprint keys");
        project
            .graphs
            .retain(|id, _| project.sprints.get(id).is_some());
        project
            .graph_demands
            .retain(|id, _| project.sprints.get(id).is_some());
        project.status = StoreStatus::Confirmed;
    } else if project.product_board || project.full_facts_order.is_some() {
        project.status = StoreStatus::Confirmed;
    }
    changes.overlays = reconcile_overlays(project);
}

fn replace_task(project: &mut ProjectSnapshot, task: Task) -> ChangeSet<TaskId, Task> {
    let mut rows = project.tasks.rows().to_vec();
    let old = rows
        .iter_mut()
        .find(|(id, _)| id == &task.id)
        .expect("known task");
    old.1 = Arc::new(task);
    let changes = project
        .tasks
        .reconcile_shared(rows)
        .expect("unique task keys");
    prune_sessions(project);
    changes
}

fn prune_sessions(project: &mut ProjectSnapshot) {
    let valid = |key: &ExecutionKey| {
        project
            .tasks
            .get(&key.task.task_id)
            .is_some_and(|t| t.execution_id.as_ref() == Some(&key.execution_id))
    };
    project.sessions.retain(|key, _| valid(key));
    project.session_orders.retain(|key, _| valid(key));
    project.histories.retain(|key, _| valid(key));
}

fn reconcile_overlays(project: &mut ProjectSnapshot) -> ChangeSet<TaskId, TaskOverlay> {
    let facts: HashMap<_, _> = project
        .facts
        .as_ref()
        .into_iter()
        .flat_map(|f| f.tasks.iter())
        .map(|row| (&row.task_id, row))
        .collect();
    let rows = project
        .tasks
        .rows()
        .iter()
        .filter_map(|(id, task)| {
            let saved = project.board_acceptances.as_ref();
            let board = saved.and_then(|rows| rows.get(id));
            let facts_order = project
                .scoped_facts_orders
                .get(id)
                .copied()
                .or(project.full_facts_order);
            let board_owns_acceptance = saved.is_some()
                && facts_order
                    .zip(project.board_order)
                    .is_none_or(|(facts, board)| facts <= board);
            let mut row = facts
                .get(id)
                .filter(|row| row.execution_id == task.execution_id)
                .map(|row| (*row).clone())
                .or_else(|| {
                    board
                        .filter(|_| board_owns_acceptance)
                        .map(|_| TaskOverlay {
                            task_id: id.clone(),
                            execution_id: task.execution_id.clone(),
                            checkout: None,
                            target_branch: None,
                            status: None,
                            result: None,
                            acceptance: None,
                            review: None,
                            git: None,
                            pending_result: None,
                            comments: None,
                            recorded_edit_paths: None,
                            presentation: task.presentation.clone(),
                        })
                })?;
            if board_owns_acceptance {
                row.acceptance = board.cloned();
                if row.checkout.is_some() {
                    row.checkout.clone_from(&task.checkout);
                }
                if row.target_branch.is_some() {
                    row.target_branch.clone_from(&task.target_branch);
                }
                if row.status.is_some() {
                    row.status = task.status;
                }
                // A fresh board owns saved conflict, disposition and integration
                // facts. The folder witness is only hydrated by product.facts.
                let workspace_digest = row.presentation.workspace_digest;
                row.presentation = task.presentation.clone();
                row.presentation.workspace_digest =
                    row.presentation.workspace_digest.or(workspace_digest);
            }
            if let (Some(accepted), Some(result)) = (&mut row.acceptance, &row.result) {
                let exact = match &accepted.version {
                    AcceptanceVersion::Exact(id) => result.source_version.as_ref() == Some(id),
                    AcceptanceVersion::Legacy(n) => {
                        *n <= ((1 << 53) - 1)
                            && result.source_version.as_deref() == Some(&n.to_string())
                    }
                };
                if accepted.display_version.is_none() && exact && accepted.digest == result.digest {
                    accepted.display_version = Some(result.version);
                }
            }
            let reopening = matches!(
                task.status,
                None | Some(
                    TaskStatus::Working | TaskStatus::NeedsYou | TaskStatus::ClosedUnverified
                )
            ) || task.projection.as_ref().is_some_and(|projection| {
                projection
                    .warnings
                    .iter()
                    .any(|w| w == "owner_completed_externally")
            });
            if reopening {
                row.acceptance = None;
            }
            Some((id.clone(), row))
        })
        .collect::<Vec<_>>();
    project
        .overlays
        .reconcile(rows)
        .expect("validated overlay keys")
}

fn merge_native(registration: &Project, project: &ProjectSnapshot, row: TaskProjection) -> Task {
    let id = TaskId::from(row.task_id.as_str());
    let mut task = task_record(registration, row, &Value::Null);
    if let Some(old) = project.tasks.get(&id) {
        task.sprint_id = old.sprint_id.clone();
        task.checkout = old.checkout.clone();
        task.target_branch = old.target_branch.clone();
        task.dependencies = old.dependencies.clone();
        task.settings = old.settings.clone();
        task.presentation = old.presentation.clone();
        if old.title != old.projection.as_ref().and_then(|row| row.title.clone()) {
            task.title = old.title.clone();
        }
        if task.source_version == old.source_version {
            task.description = task.description.or_else(|| old.description.clone());
        }
    }
    task
}

fn install_delta(
    project: &mut ProjectSnapshot,
    read: &ReadIdentity,
    delta: DeltaBatch,
) -> Option<ChangeSet<TaskId, Task>> {
    let fail = |project: &mut ProjectSnapshot| {
        project.status = StoreStatus::Stale;
        project.cursor = None;
        None
    };
    if !current_generation(project, read)
        || project.generation.as_deref() != Some(&delta.generation)
    {
        return fail(project);
    }
    let Some(cursor) = project.cursor else {
        return fail(project);
    };
    if delta.through_sequence <= cursor {
        return Some(ChangeSet::default());
    }
    if cursor.get().checked_add(1) != Some(delta.from_sequence.get()) {
        return fail(project);
    }
    let Some(registration) = project.project.clone() else {
        return fail(project);
    };
    let mut rows = project.tasks.rows().to_vec();
    for change in delta.changes {
        let key = TaskId::from(change.id);
        let at = rows.iter().position(|(id, _)| *id == key);
        let base = at
            .and_then(|index| rows[index].1.source_version)
            .map_or(0, Version::get);
        if change.kind != EntityKind::Task || base != change.base_version.get() {
            return fail(project);
        }
        match change.operation {
            DeltaOperation::Upsert(PublicEntity::TaskProjection(row)) => {
                let task = Arc::new(merge_native(&registration, project, row));
                if let Some(index) = at {
                    rows[index].1 = task;
                } else {
                    rows.push((key, task));
                }
            }
            DeltaOperation::Remove => {
                if let Some(index) = at {
                    rows.remove(index);
                } else {
                    return fail(project);
                }
            }
            _ => return fail(project),
        }
    }
    let changes = project
        .tasks
        .reconcile_shared(rows)
        .expect("unique delta keys");
    project.cursor = Some(delta.through_sequence);
    prune_sessions(project);
    Some(changes)
}

fn install_decisions(
    project: &mut ProjectSnapshot,
    key: &ExecutionKey,
    order: u64,
    revision: Option<String>,
    decisions: Option<Vec<Decision>>,
) -> bool {
    let Some(revision) = revision else {
        return false;
    };
    if project
        .session_orders
        .get(key)
        .is_some_and(|&old| order < old)
    {
        return false;
    }
    let history = project.histories.entry(key.clone()).or_default();
    let previous = history.confirmed_decision_revision.as_deref();
    if decisions.is_none() && (previous.is_none() || previous == Some(&revision)) {
        return false;
    }
    // A changed revision without the decision page cannot keep presenting
    // old questions as actionable. It also does not confirm an empty list.
    let confirmed = decisions.is_some();
    let coverage_changed = previous.is_some() != confirmed;
    if confirmed {
        history.confirmed_decision_revision = Some(revision);
    } else {
        history.confirmed_decision_revision = None;
    }
    project.session_orders.insert(key.clone(), order);
    let decisions = decisions.unwrap_or_default();
    if project
        .sessions
        .get(key)
        .is_some_and(|held| held.decisions == decisions)
    {
        return coverage_changed;
    }
    let mut session = session_for_update(project, key);
    session.decisions = decisions;
    project.sessions.insert(key.clone(), Arc::new(session));
    true
}

fn session_for_update(project: &ProjectSnapshot, key: &ExecutionKey) -> TaskSession {
    project.sessions.get(key).map_or_else(
        || TaskSession {
            plan: None,
            execution: key.clone(),
            rows: Vec::new(),
            workers: Vec::new(),
            decisions: Vec::new(),
        },
        |held| held.as_ref().clone(),
    )
}

fn install_history(
    project: &mut ProjectSnapshot,
    key: ExecutionKey,
    read: ReadIdentity,
    page: ReadPage<HistoryRow>,
) -> Result<Option<(ExecutionKey, HistoryChanges<ConversationRow>)>, StoreError> {
    let current = project.histories.entry(key.clone()).or_default();
    let reset = current.generation.is_some()
        && read.service_generation.is_some()
        && current.generation != read.service_generation;
    if page
        .items
        .iter()
        .any(|row| row.sequence > page.high_watermark)
    {
        return Err(StoreError::InvalidRead("invalid_history_position"));
    }
    let keys = history_keys(&[], &page.items).map_err(StoreError::InvalidRead)?;
    let first = page.items.iter().map(|row| row.sequence).min();
    let prepend = first
        .zip(current.first_sequence)
        .is_some_and(|(new, old)| new < old);
    let forward = !prepend
        && (reset
            || (read.order >= current.order
                && current
                    .high_watermark
                    .is_none_or(|old| page.high_watermark >= old)));
    let mut rows: HashMap<_, _> = if reset {
        HashMap::new()
    } else {
        current.rows.rows().iter().cloned().collect()
    };
    let mut positions = if reset {
        HashMap::new()
    } else {
        current.positions.clone()
    };
    for (id, row) in keys.into_iter().zip(page.items) {
        if rows
            .get(&id)
            .and_then(|held| held.revision)
            .is_some_and(|rev| rev >= row.revision)
        {
            continue;
        }
        positions.insert(id.clone(), row.sequence);
        rows.insert(
            id.clone(),
            Arc::new(ConversationRow {
                key: id,
                revision: Some(row.revision),
                kind: row.kind,
                text: row.text,
                recorded_at: Some(row.recorded_at),
                attempt: row.worker_dispatch.map(|dispatch| WorkerAttempt {
                    worker_id: dispatch.worker_id.into(),
                    attempt_id: dispatch.attempt_id,
                    role_label: dispatch.role_label,
                    terminal_status: dispatch.terminal_status,
                    update_only: dispatch.update_only,
                }),
            }),
        );
    }
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|(a, _), (b, _)| {
        positions[a]
            .cmp(&positions[b])
            .then_with(|| history_key_order(a).cmp(history_key_order(b)))
    });
    let changes = current
        .rows
        .reconcile_shared(rows)
        .expect("validated history keys");
    current.positions = positions;
    if prepend || current.first_sequence.is_none() || reset {
        current.earlier_cursor = page.prev_cursor;
        current.first_sequence = first;
    }
    if forward {
        current.order = read.order;
        current.high_watermark = Some(page.high_watermark);
        current.tail_cursor = page.tail_cursor;
        current.decision_revision = page.decision_revision;
    }
    if read.service_generation.is_some() {
        current.generation = read.service_generation;
    }
    Ok(Some((key, changes)))
}

fn history_key_order(key: &ConversationKey) -> &str {
    match key {
        ConversationKey::History(id) => id.as_str(),
        ConversationKey::LegacySequence(_) => "",
    }
}

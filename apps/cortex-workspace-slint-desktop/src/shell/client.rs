//! The client state the shell reads, kept on the UI thread.
//!
//! The background bootstrap owns the authoritative `WorkspaceStore` and sends ordered
//! row changes (`bootstrap::Event`). [`ClientIndex`] applies the same changes to its own
//! lists, rebuilds a `StoreSnapshot` from them and derives the shared selectors'
//! `WorkspaceIndex` (project summaries, task views, the inbox) and the sidebar's unseen
//! marks from it. Nothing here reads from the service: it only asks the app for the
//! boards it still needs ([`ClientIndex::take_wanted_boards`]).
//!
//! What the board reply does not carry to the UI thread (card facts, the archived set,
//! the project status read) stays out of the mirror, so the shell's views treat those
//! as not read yet, never as empty.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use workspace_client_core::{
    bootstrap::{Event, StartupState},
    client::ClientError,
    diff::{ChangeSet, KeyedRows, RowOp},
    model::{
        ConnectionInfo, ConnectionState, Machine, MachineId, MachineKind, Project, ProjectKey,
        Sprint, SprintId, Task, TaskId, TaskOverlay,
    },
    store::{
        selectors::{home_view, inbox_items, HomeView, InboxRow},
        sidebar_seen::SidebarAvailability,
        unseen::{LegacySeen, UnseenInput, UnseenKey, UnseenState, VisibleRow},
        BoardChanges, ProjectSummary, StoreChanges, StoreSnapshot, StoreStatus, TaskView,
        WorkspaceIndex,
    },
};

/// Applies sequential row operations to a plain list. Returns false (and stops) when an
/// operation does not fit the list, which means the list went out of step.
pub fn apply_rows<K: Clone, T>(rows: &mut Vec<(K, Arc<T>)>, changes: &ChangeSet<K, T>) -> bool {
    for change in changes.operations() {
        match change {
            RowOp::Insert { key, index, row } => {
                if *index > rows.len() {
                    return false;
                }
                rows.insert(*index, (key.clone(), row.clone()));
            }
            RowOp::Remove { index, .. } => {
                if *index >= rows.len() {
                    return false;
                }
                rows.remove(*index);
            }
            RowOp::Update { key, index, row } => {
                let Some(slot) = rows.get_mut(*index) else {
                    return false;
                };
                *slot = (key.clone(), row.clone());
            }
            RowOp::Move { from, to, .. } => {
                if *from >= rows.len() {
                    return false;
                }
                let moved = rows.remove(*from);
                if *to > rows.len() {
                    return false;
                }
                rows.insert(*to, moved);
            }
        }
    }
    true
}

#[derive(Default)]
struct Board {
    tasks: Vec<(TaskId, Arc<Task>)>,
    sprints: Vec<(SprintId, Arc<Sprint>)>,
    overlays: Vec<(TaskId, Arc<TaskOverlay>)>,
    /// A board reply arrived for this project (on this connection).
    read: bool,
}

/// The storage key of the device-local seen marks of a machine (shared with `bootstrap`).
pub fn unseen_key(machine: &str) -> String {
    format!("native.unseen.v1:{machine}")
}

/// The UI-thread mirror of the client state. See the module documentation.
pub struct ClientIndex {
    machine: MachineId,
    state: Option<StartupState>,
    machines: Vec<(MachineId, Arc<Machine>)>,
    registry: Vec<(ProjectKey, Arc<Project>)>,
    boards: BTreeMap<ProjectKey, Board>,
    snapshot: StoreSnapshot,
    index: WorkspaceIndex,
    unseen: UnseenState,
    open: Option<VisibleRow>,
    loaded: bool,
    read_issue: Option<String>,
    wanted: Vec<ProjectKey>,
    requested: BTreeSet<ProjectKey>,
    out_of_step: bool,
}

impl ClientIndex {
    /// The mirror of `machine` (the shell's machine id, "local" for this computer), with
    /// the device-local seen marks read back from storage (`legacy`, possibly empty).
    pub fn new(machine: &str, legacy: Option<&str>) -> Self {
        let machine = MachineId::from(machine);
        let mut unseen = UnseenState::default();
        // The bootstrap offers no shared seen-mark reads or writes to the UI thread, so
        // marks stay on this device (the webview's legacy mode).
        unseen.set_availability(machine.clone(), SidebarAvailability::Legacy);
        if let Some(text) = legacy {
            unseen.set_legacy(machine.clone(), LegacySeen::decode(text));
        }
        Self {
            machine,
            state: None,
            machines: Vec::new(),
            registry: Vec::new(),
            boards: BTreeMap::new(),
            snapshot: StoreSnapshot::default(),
            index: WorkspaceIndex::default(),
            unseen,
            open: None,
            loaded: false,
            read_issue: None,
            wanted: Vec::new(),
            requested: BTreeSet::new(),
            out_of_step: false,
        }
    }

    pub fn machine_id(&self) -> &MachineId {
        &self.machine
    }

    pub fn state(&self) -> Option<&StartupState> {
        self.state.as_ref()
    }

    pub fn connected(&self) -> bool {
        matches!(&self.state, Some(StartupState::Connection(info)) if info.state == ConnectionState::Connected)
    }

    /// The service cannot be reached (`unreachable` in workspace.tsx).
    pub fn unreachable(&self) -> bool {
        match &self.state {
            Some(StartupState::Connection(info)) => matches!(
                info.state,
                ConnectionState::Disconnected | ConnectionState::Unavailable
            ),
            Some(StartupState::Unavailable) => true,
            _ => false,
        }
    }

    /// The first coherent read of the machine finished (`store.loaded()`).
    pub fn loaded(&self) -> bool {
        self.loaded
    }

    /// A read failed (`store.readIssue()`), with the service's words when it gave any.
    pub fn read_issue(&self) -> Option<&str> {
        self.read_issue.as_deref()
    }

    /// Whether the read issue flag is set (the words may be empty).
    pub fn has_read_issue(&self) -> bool {
        self.read_issue.is_some()
    }

    /// The rows went out of step with the producer; a restart of the client reads afresh.
    pub fn out_of_step(&self) -> bool {
        self.out_of_step
    }

    pub fn index(&self) -> &WorkspaceIndex {
        &self.index
    }

    pub fn snapshot(&self) -> &StoreSnapshot {
        &self.snapshot
    }

    /// The machine record as the service last reported it.
    pub fn machine(&self) -> Option<&Arc<Machine>> {
        self.machines
            .iter()
            .find(|(id, _)| id == &self.machine)
            .map(|(_, machine)| machine)
    }

    /// Projects registered on the shell's machine.
    pub fn project_count(&self) -> usize {
        self.registry
            .iter()
            .filter(|(key, _)| key.machine_id == self.machine)
            .count()
    }

    /// The project summaries of the shell's machine, in the index's order.
    pub fn projects(&self) -> Vec<Arc<ProjectSummary>> {
        self.index
            .summaries
            .rows()
            .iter()
            .filter(|(key, _)| key.machine_id == self.machine)
            .map(|(_, summary)| summary.clone())
            .collect()
    }

    /// Every board of the machine has been read, or nothing more will arrive for now
    /// (offline, or a read failed). The sidebar shows no list before that (frame.tsx).
    pub fn settled(&self) -> bool {
        self.unreachable()
            || self.read_issue.is_some()
            || (self.loaded
                && self
                    .registry
                    .iter()
                    .filter(|(key, _)| key.machine_id == self.machine)
                    .all(|(key, _)| self.boards.get(key).is_some_and(|board| board.read)))
    }

    pub fn home(&self) -> HomeView {
        home_view(&self.index, &self.machine)
    }

    pub fn inbox(&self) -> Vec<InboxRow> {
        inbox_items(&self.index, Some(&self.machine))
    }

    pub fn archived(&self) -> usize {
        self.index
            .archive
            .rows()
            .iter()
            .filter(|(key, _)| key.project.machine_id == self.machine)
            .count()
    }

    /// A task view of the shell's machine by task id.
    pub fn task(&self, id: &str) -> Option<&Arc<TaskView>> {
        self.index
            .views
            .rows()
            .iter()
            .chain(self.index.archive.rows())
            .find(|(key, _)| key.project.machine_id == self.machine && key.task_id.as_str() == id)
            .map(|(_, view)| view)
    }

    /// Whether a sidebar row (`t:<task>` or `s:<sprint>`) of `project` shows as unseen.
    pub fn unseen(&self, project: &ProjectKey, row: &str) -> bool {
        self.unseen
            .rows()
            .get(&UnseenKey {
                project: project.clone(),
                row: row.into(),
            })
            .is_some_and(|row| row.unseen)
    }

    /// The seen-mark rule set, as the shared selectors' `SideKeep`.
    pub fn keep(&self) -> &UnseenState {
        &self.unseen
    }

    /// The device-local seen marks of the machine, encoded for storage.
    pub fn legacy_marks(&self) -> Option<String> {
        self.unseen.legacy(&self.machine).map(|seen| seen.encode())
    }

    /// The row on view (the open task or sprint): its change counts as seen.
    pub fn set_open(&mut self, open: Option<VisibleRow>) -> bool {
        if self.open == open {
            return false;
        }
        self.open = open;
        self.update_unseen();
        true
    }

    /// Boards the app should read now. Each project is asked for once per connection.
    pub fn take_wanted_boards(&mut self) -> Vec<ProjectKey> {
        if !self.connected() {
            return Vec::new();
        }
        let wanted = std::mem::take(&mut self.wanted);
        let mut out = Vec::new();
        for key in wanted {
            if self.registry.iter().any(|(k, _)| k == &key) && self.requested.insert(key.clone()) {
                out.push(key);
            }
        }
        out
    }

    /// A board request could not be queued (the command queue was full): ask again later.
    pub fn board_not_requested(&mut self, key: ProjectKey) {
        self.requested.remove(&key);
        if !self.wanted.contains(&key) {
            self.wanted.push(key);
        }
    }

    /// Applies one bootstrap event. Returns whether anything the shell shows may change.
    pub fn accept(&mut self, event: &Event) -> bool {
        match event {
            Event::State(state) => self.state = Some(state.clone()),
            Event::MachineReadsStarted { new_connection } => {
                if *new_connection {
                    // The transport can reconnect without reporting an offline state.
                    self.requested.clear();
                    self.loaded = false;
                    for board in self.boards.values_mut() {
                        board.read = false;
                    }
                    self.wanted = self.registry.iter().map(|(key, _)| key.clone()).collect();
                }
                if !self.loaded {
                    self.read_issue = None;
                }
            }
            Event::Machines(changes) => {
                let ok = apply_rows(&mut self.machines, changes);
                self.step(ok);
            }
            Event::Projects(changes) => {
                let before: BTreeSet<_> = self.registry.iter().map(|(key, _)| key.clone()).collect();
                let ok = apply_rows(&mut self.registry, changes);
                self.step(ok);
                for (key, _) in &self.registry {
                    if !before.contains(key) && !self.wanted.contains(key) {
                        self.wanted.push(key.clone());
                    }
                }
            }
            Event::Store(changes) => self.store(changes),
            Event::MachineReadsFinished { registry_read } => {
                self.loaded = *registry_read;
                if !registry_read {
                    self.read_issue.get_or_insert_with(String::new);
                }
            }
            Event::RequestFailed(ClientError::Disconnected) if self.unreachable() => {
                // The connection band already represents an offline refresh. Do not
                // replace a real read failure with an empty issue.
            }
            Event::RequestFailed(error) => {
                self.read_issue = Some(match error {
                    ClientError::Refused { message, .. } => message.clone(),
                    ClientError::Unavailable { reason } => reason.clone(),
                    _ => String::new(),
                });
            }
            _ => return false,
        }
        self.rebuild();
        true
    }

    fn step(&mut self, ok: bool) {
        if !ok {
            self.out_of_step = true;
        }
    }

    fn store(&mut self, changes: &StoreChanges) {
        let ok = apply_rows(&mut self.machines, &changes.machines);
        self.step(ok);
        if let Some(board) = &changes.board {
            let rows = self.boards.entry(board.project.clone()).or_default();
            let ok = apply_rows(&mut rows.tasks, &board.tasks)
                && apply_rows(&mut rows.sprints, &board.sprints)
                && apply_rows(&mut rows.overlays, &board.overlays);
            rows.read = true;
            self.step(ok);
        }
    }

    fn rebuild(&mut self) {
        // Keys are unique in the producer's lists; a duplicate leaves the old rows.
        let _ = self
            .snapshot
            .machines
            .reconcile_shared(self.machines.iter().cloned());
        let keys: BTreeSet<_> = self.registry.iter().map(|(key, _)| key.clone()).collect();
        self.snapshot.projects.retain(|key, _| keys.contains(key));
        self.boards.retain(|key, _| keys.contains(key));
        for (key, project) in &self.registry {
            let rows = self.snapshot.projects.entry(key.clone()).or_default();
            if rows.project.as_ref() != Some(project) {
                rows.project = Some(project.clone());
            }
            match self.boards.get(key) {
                Some(board) => {
                    let _ = rows.tasks.reconcile_shared(board.tasks.iter().cloned());
                    let _ = rows.sprints.reconcile_shared(board.sprints.iter().cloned());
                    let _ = rows.overlays.reconcile_shared(board.overlays.iter().cloned());
                    rows.status = if board.read {
                        StoreStatus::Confirmed
                    } else {
                        StoreStatus::Loading
                    };
                }
                None => rows.status = StoreStatus::Loading,
            }
        }
        self.index.reconcile(&self.snapshot);
        self.update_unseen();
    }

    fn update_unseen(&mut self) {
        let keys: Vec<_> = self
            .index
            .summaries
            .rows()
            .iter()
            .filter(|(key, _)| key.machine_id == self.machine)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(input) =
                UnseenInput::project_rows(&self.index, &self.snapshot, &key, self.open.as_ref(), true)
            {
                self.unseen.update(input);
            }
        }
    }
}

/// Seeded client state, as the screen-check harness and the tests feed it to the shell:
/// one connected machine, its projects and their boards, in the bootstrap's own event
/// shapes.
pub struct Seed {
    pub machine: String,
    pub name: String,
    pub projects: Vec<Project>,
    pub boards: Vec<(String, Vec<Task>, Vec<Sprint>)>,
}

impl Seed {
    pub fn new(machine: &str) -> Self {
        Self {
            machine: machine.into(),
            name: "This computer".into(),
            projects: Vec::new(),
            boards: Vec::new(),
        }
    }

    pub fn key(&self, project: &str) -> ProjectKey {
        ProjectKey {
            machine_id: self.machine.as_str().into(),
            project_id: project.into(),
        }
    }

    fn machine_row(&self, state: ConnectionState) -> Machine {
        Machine {
            id: self.machine.as_str().into(),
            name: self.name.clone(),
            kind: MachineKind::Local,
            connection: ConnectionInfo {
                state,
                reason: None,
                path: None,
            },
            capabilities: None,
            facts: None,
        }
    }

    /// The connection, the machine, its projects, every board and the end of the
    /// machine reads, in the order the bootstrap delivers them.
    pub fn events(&self) -> Vec<Event> {
        let connected = ConnectionInfo {
            state: ConnectionState::Connected,
            reason: None,
            path: None,
        };
        let mut machines = KeyedRows::default();
        let mut events = vec![
            Event::State(StartupState::Connection(connected)),
            Event::Machines(
                machines
                    .reconcile([(
                        MachineId::from(self.machine.as_str()),
                        self.machine_row(ConnectionState::Connected),
                    )])
                    .expect("one machine"),
            ),
        ];
        let mut projects = KeyedRows::default();
        events.push(Event::Projects(
            projects
                .reconcile(
                    self.projects
                        .iter()
                        .map(|project| (self.key(project.id.as_str()), project.clone())),
                )
                .expect("unique projects"),
        ));
        events.push(Event::MachineReadsFinished { registry_read: true });
        for (project, tasks, sprints) in &self.boards {
            events.push(Event::Store(Box::new(StoreChanges {
                board: Some(BoardChanges {
                    project: self.key(project),
                    tasks: KeyedRows::default()
                        .reconcile(tasks.iter().map(|task| (task.id.clone(), task.clone())))
                        .expect("unique tasks"),
                    sprints: KeyedRows::default()
                        .reconcile(sprints.iter().map(|sprint| (sprint.id.clone(), sprint.clone())))
                        .expect("unique sprints"),
                    overlays: ChangeSet::default(),
                    metadata_changed: false,
                }),
                ..StoreChanges::default()
            })));
        }
        events
    }

    /// The machine going offline after the seeded reads.
    pub fn offline(&self) -> Vec<Event> {
        let info = ConnectionInfo {
            state: ConnectionState::Disconnected,
            reason: None,
            path: None,
        };
        vec![Event::State(StartupState::Connection(info))]
    }
}

#[cfg(test)]
mod tests;

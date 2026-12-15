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
//!
//! Conversations: the shell follows the execution of the task on view (one at a time,
//! [`ClientIndex::want_follow`]) and pulls its history frames one by one
//! ([`ClientIndex::take_frame_pull`]); each accepted page's row changes and the
//! session installed with its decisions are applied to [`Conversation`]. A stream
//! counts only for the execution it was opened for: when tasks are switched quickly, an
//! earlier task's stream (and its end) never stands in for the task now on view.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use workspace_client_core::{
    bootstrap::{Event, StartupState},
    client::{ClientError, SubscriptionId},
    diff::{ChangeSet, KeyedRows, RowOp},
    model::{
        ConnectionInfo, ConnectionState, ConversationKey, ConversationRow, ExecutionKey, Machine,
        MachineId, MachineKind, Project, ProjectKey, ReadScope, RefreshReason, Sprint, SprintId,
        Task, TaskId, TaskKey, TaskOverlay, TaskPlan, TaskSession,
    },
    store::{
        selectors::{home_view, inbox_items, HomeView, InboxRow},
        sidebar_seen::SidebarAvailability,
        unseen::{LegacySeen, UnseenInput, UnseenKey, UnseenState, VisibleRow},
        BoardChanges, ProjectSummary, StoreChanges, StoreEffect, StoreSnapshot, StoreStatus,
        TaskView, WorkspaceIndex,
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

/// One execution's conversation as the bootstrap delivered it: its retained rows in the
/// store's order and the session installed with its decisions (workers and decisions).
#[derive(Default)]
pub struct Conversation {
    pub rows: Vec<(ConversationKey, Arc<ConversationRow>)>,
    pub session: Option<Arc<TaskSession>>,
    pub plan_detail: Option<TaskPlan>,
    pub plan_failed: bool,
    /// Changes whenever the accepted plan or its connection is replaced.
    pub plan_epoch: u64,
    /// Reader request identity and the cursor it was issued from.
    pub plan_request: Option<(u64, Option<u64>)>,
    /// A history page was accepted: an empty list means nothing was said yet.
    pub read: bool,
}

impl Conversation {
    fn invalidate_plan(&mut self) {
        self.plan_detail = None;
        self.plan_failed = false;
        self.plan_request = None;
        self.plan_epoch += 1;
    }

    fn plan_page(&mut self, request: u64, cursor: Option<u64>, page: Option<&TaskPlan>) -> bool {
        if self.plan_request != Some((request, cursor)) {
            return false;
        }
        self.plan_request = None;
        let Some(summary) = self.session.as_ref().and_then(|s| s.plan.as_ref()) else {
            return false;
        };
        if cursor != self.plan_detail.as_ref().and_then(|p| p.history_cursor) && cursor.is_some() {
            return false;
        }
        let Some(page) = page.filter(|p| {
            p.revision == summary.revision
                && p.version == summary.version
                && summary.total.is_none_or(|total| total == p.nodes.len())
        }) else {
            self.plan_failed = true;
            return true;
        };
        if let Some(cursor) = cursor {
            let Some(detail) = self.plan_detail.as_mut() else {
                return false;
            };
            if detail.nodes != page.nodes || page.history_cursor.is_some_and(|next| next >= cursor)
            {
                self.plan_failed = true;
                return true;
            }
            detail.history.extend_from_slice(&page.history);
            detail.history_cursor = page.history_cursor;
        } else {
            self.plan_detail = Some(page.clone());
        }
        self.plan_failed = false;
        true
    }
}

/// The execution the shell follows and where its history stream stands.
struct Follow {
    execution: ExecutionKey,
    subscription: Option<SubscriptionId>,
    /// The next frame should be pulled (the stream is ready, or a page just arrived).
    pull: bool,
    /// Retry a lost stream once until a fresh frame confirms the follow.
    ended: bool,
    retried: bool,
    resync: bool,
    /// The transport did not take the follow or the frame pull. It is asked again once
    /// another answer arrives (which frees room in its queue), never at once.
    deferred: bool,
}

/// Where the machine's settings read (`config.read`, for the Settings pages) stands.
/// It is read when a Settings page first needs it and kept for the connection; a new
/// connection reads it again, so values read before it are never shown as current.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SettingsRead {
    #[default]
    NotRead,
    Reading,
    Read(Arc<serde_json::Value>),
    /// The read failed, with the service's words when it gave any.
    Failed(String),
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
    conversations: BTreeMap<ExecutionKey, Conversation>,
    follow: Option<Follow>,
    settings: SettingsRead,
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
            conversations: BTreeMap::new(),
            follow: None,
            settings: SettingsRead::NotRead,
        }
    }

    /// The machine's settings read.
    pub fn settings(&self) -> &SettingsRead {
        &self.settings
    }

    /// Whether the shell should read the settings now: connected and not read (or read
    /// out) on this connection. A failed read is read again only after [`Self::retry_settings`].
    pub fn want_settings(&mut self) -> bool {
        if !self.connected() || self.settings != SettingsRead::NotRead {
            return false;
        }
        self.settings = SettingsRead::Reading;
        true
    }

    /// The settings read could not be queued: ask again with a later refresh.
    pub fn settings_not_requested(&mut self) {
        if self.settings == SettingsRead::Reading {
            self.settings = SettingsRead::NotRead;
        }
    }

    /// Try again after a failed settings read.
    pub fn retry_settings(&mut self) -> bool {
        if !matches!(self.settings, SettingsRead::Failed(_)) {
            return false;
        }
        self.settings = SettingsRead::NotRead;
        true
    }

    /// The conversation of an execution, once anything of it arrived.
    pub fn conversation(&self, execution: &ExecutionKey) -> Option<&Conversation> {
        self.conversations.get(execution)
    }

    pub fn conversation_mut(&mut self, execution: &ExecutionKey) -> Option<&mut Conversation> {
        self.conversations.get_mut(execution)
    }

    /// The current execution of a task of the shell's machine, when it has started.
    pub fn execution_of(&self, task: &str) -> Option<ExecutionKey> {
        let view = self.task(task)?;
        let execution_id = view
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.execution_id.clone())
            .or_else(|| view.task.execution_id.clone())?;
        Some(ExecutionKey {
            task: TaskKey {
                project: view.key.project.clone(),
                task_id: view.key.task_id.clone(),
            },
            execution_id,
        })
    }

    /// Whether the shell should start following `execution` now: connected, and not
    /// already following it (or its stream ended). Following another execution
    /// replaces the previous one; the transport ends the old stream.
    pub fn want_follow(&mut self, execution: &ExecutionKey) -> bool {
        if !self.connected() {
            return false;
        }
        let previous = self.follow.as_ref().filter(|f| &f.execution == execution);
        if previous.is_some_and(|f| !f.ended || !f.resync || f.retried) {
            return false;
        }
        self.follow = Some(Follow {
            execution: execution.clone(),
            subscription: None,
            pull: false,
            ended: false,
            retried: previous.is_some(),
            resync: false,
            deferred: false,
        });
        true
    }

    /// After an answer: a follow or frame pull the transport did not take is asked again.
    fn resume_deferred(&mut self) {
        let Some(follow) = self.follow.as_mut().filter(|f| f.deferred) else {
            return;
        };
        if follow.subscription.is_none() {
            self.follow = None;
        } else {
            follow.deferred = false;
            follow.pull = !follow.ended;
        }
    }

    /// A follow request could not be queued: ask again with a later refresh.
    pub fn follow_not_requested(&mut self) {
        self.follow = None;
    }

    /// The execution followed now, unless its stream ended.
    pub fn following(&self) -> Option<&ExecutionKey> {
        self.follow
            .as_ref()
            .filter(|f| !f.ended)
            .map(|f| &f.execution)
    }

    /// The history frame to pull now, once per ready stream or accepted page.
    pub fn take_frame_pull(&mut self) -> Option<SubscriptionId> {
        let follow = self.follow.as_mut().filter(|f| f.pull && !f.ended)?;
        follow.pull = false;
        follow.subscription
    }

    /// A frame request could not be queued: pull again with the next event.
    pub fn frame_not_requested(&mut self) {
        if let Some(follow) = self.follow.as_mut() {
            follow.pull = true;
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
            Event::PlanPage {
                reader_request,
                execution,
                cursor,
                result,
            } => {
                let Some(read) = self.conversations.get_mut(execution) else {
                    return false;
                };
                return read.plan_page(*reader_request, *cursor, result.as_ref().ok());
            }
            Event::State(state) => self.state = Some(state.clone()),
            Event::MachineReadsStarted { new_connection } => {
                if *new_connection {
                    // The transport can reconnect without reporting an offline state.
                    self.requested.clear();
                    self.loaded = false;
                    for board in self.boards.values_mut() {
                        board.read = false;
                    }
                    // The store retains history rows across connections but
                    // requires a fresh session, even for the same execution.
                    self.snapshot.projects.clear();
                    for conversation in self.conversations.values_mut() {
                        conversation.session = None;
                        conversation.invalidate_plan();
                    }
                    self.wanted = self.registry.iter().map(|(key, _)| key.clone()).collect();
                    // A new connection has no stream: follow the task on view again.
                    self.follow = None;
                    // A read out on the old connection gets no answer, and values read
                    // on it may have changed while the service was away: read again.
                    self.settings = SettingsRead::NotRead;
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
                let before: BTreeSet<_> =
                    self.registry.iter().map(|(key, _)| key.clone()).collect();
                let ok = apply_rows(&mut self.registry, changes);
                self.step(ok);
                for (key, _) in &self.registry {
                    if !before.contains(key) && !self.wanted.contains(key) {
                        self.wanted.push(key.clone());
                    }
                }
            }
            Event::Store(changes) => self.store(changes),
            Event::Settings(result) => {
                self.resume_deferred();
                self.settings = match result {
                    Ok(value) => SettingsRead::Read(Arc::new(value.clone())),
                    Err(error) => SettingsRead::Failed(match error {
                        ClientError::Refused { message, .. } => message.clone(),
                        ClientError::Unavailable { reason } => reason.clone(),
                        _ => String::new(),
                    }),
                };
                return true;
            }
            Event::HistoryReady(id, execution) => {
                // Only a stream of the execution on view counts. The transport keeps one
                // stream, so the latest one ready for it replaces an earlier one: an
                // A, B, A switch can deliver A's first stream and its end before A's new one.
                let Some(follow) = self.follow.as_mut().filter(|f| &f.execution == execution)
                else {
                    return false;
                };
                follow.subscription = Some(*id);
                follow.pull = true;
                follow.ended = false;
                follow.deferred = false;
                return false;
            }
            Event::HistoryEnded(id, error) => {
                if let Some(follow) = self.follow.as_mut().filter(|f| f.subscription == Some(*id)) {
                    follow.ended = true;
                    follow.pull = false;
                    follow.resync |= matches!(
                        error,
                        Some(
                            ClientError::Disconnected
                                | ClientError::Unavailable { .. }
                                | ClientError::InvalidMessage
                        )
                    );
                }
                return false;
            }
            Event::FollowNotAdmitted(execution, _) => {
                // No stream opens for it: follow it again after the next answer.
                if let Some(follow) = self
                    .follow
                    .as_mut()
                    .filter(|f| &f.execution == execution && f.subscription.is_none())
                {
                    follow.deferred = true;
                }
                return false;
            }
            Event::FrameNotAdmitted(id, _) => {
                if let Some(follow) = self
                    .follow
                    .as_mut()
                    .filter(|f| f.subscription == Some(*id) && !f.ended)
                {
                    follow.deferred = true;
                }
                return false;
            }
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
        self.resume_deferred();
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
        if let Some(key) = &changes.reset_conversations {
            self.snapshot.projects.remove(key);
            self.conversations
                .retain(|execution, _| &execution.task.project != key);
            if self
                .follow
                .as_ref()
                .is_some_and(|f| &f.execution.task.project == key)
            {
                self.follow = None;
            }
        }
        if let Some(board) = &changes.board {
            let rows = self.boards.entry(board.project.clone()).or_default();
            let ok = apply_rows(&mut rows.tasks, &board.tasks)
                && apply_rows(&mut rows.sprints, &board.sprints)
                && apply_rows(&mut rows.overlays, &board.overlays);
            rows.read = true;
            self.step(ok);
        }
        for effect in &changes.effects {
            if let StoreEffect::Refresh {
                scope: ReadScope::Project(project),
                reason: RefreshReason::ResyncRequired,
            } = effect
            {
                if let Some(board) = self.boards.get_mut(project) {
                    board.read = false;
                }
                if let Some(follow) = self
                    .follow
                    .as_mut()
                    .filter(|f| &f.execution.task.project == project)
                {
                    follow.resync = true;
                }
            }
        }
        if let Some((execution, changes)) = &changes.history {
            let conversation = self.conversations.entry(execution.clone()).or_default();
            let ok = apply_rows(&mut conversation.rows, changes);
            conversation.read = true;
            self.step(ok);
            if let Some(follow) = self.follow.as_mut().filter(|f| &f.execution == execution) {
                follow.pull = true;
                follow.retried = false;
                follow.resync = false;
            }
        }
        if let Some(session) = &changes.session {
            // Both the conversation and the board use the store's accepted session.
            let Some(rows) = self
                .snapshot
                .projects
                .get_mut(&session.execution.task.project)
                .filter(|rows| rows.belongs_to_current_execution(&session.execution))
            else {
                return;
            };
            rows.mirror_session(session);
            let conversation = self
                .conversations
                .entry(session.execution.clone())
                .or_default();
            if conversation.session.as_ref().and_then(|s| s.plan.as_ref()) != session.plan.as_ref()
            {
                conversation.invalidate_plan();
            }
            conversation.session = Some(session.clone());
        }
    }

    fn rebuild(&mut self) {
        // Keys are unique in the producer's lists; a duplicate leaves the old rows.
        let _ = self
            .snapshot
            .machines
            .reconcile_shared(self.machines.iter().cloned());
        let keys: BTreeSet<_> = self.registry.iter().map(|(key, _)| key.clone()).collect();
        self.requested.retain(|key| keys.contains(key));
        self.snapshot.projects.retain(|key, _| keys.contains(key));
        self.boards.retain(|key, _| keys.contains(key));
        self.conversations
            .retain(|execution, _| keys.contains(&execution.task.project));
        for (key, project) in &self.registry {
            let rows = self.snapshot.projects.entry(key.clone()).or_default();
            if rows.project.as_ref() != Some(project) {
                rows.project = Some(project.clone());
            }
            match self.boards.get(key) {
                Some(board) => {
                    let changes = rows.tasks.reconcile_shared(board.tasks.iter().cloned());
                    if changes.is_ok_and(|changes| !changes.is_empty()) {
                        rows.prune_obsolete_sessions();
                        self.conversations.retain(|execution, _| {
                            &execution.task.project != key
                                || rows.belongs_to_current_execution(execution)
                        });
                    }
                    let _ = rows.sprints.reconcile_shared(board.sprints.iter().cloned());
                    let _ = rows
                        .overlays
                        .reconcile_shared(board.overlays.iter().cloned());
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
                UnseenInput::board_rows(&self.index, &self.snapshot, &key, self.open.as_ref(), true)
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
    /// Hydrated task facts (a result, the execution) by project, sent with its board.
    pub overlays: Vec<(String, TaskOverlay)>,
    /// Conversations by execution: the retained rows and the installed session, sent
    /// after the boards as the history follow delivers them.
    pub conversations: Vec<(ExecutionKey, Vec<ConversationRow>, Option<TaskSession>)>,
    /// The machine's settings read model (`config.read`), answered as the bootstrap
    /// answers a settings read; None leaves the settings unread.
    pub settings: Option<serde_json::Value>,
}

impl Seed {
    pub fn new(machine: &str) -> Self {
        Self {
            machine: machine.into(),
            name: "This computer".into(),
            projects: Vec::new(),
            boards: Vec::new(),
            overlays: Vec::new(),
            conversations: Vec::new(),
            settings: None,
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
        events.push(Event::MachineReadsFinished {
            registry_read: true,
        });
        for (project, tasks, sprints) in &self.boards {
            events.push(Event::Store(Box::new(StoreChanges {
                board: Some(BoardChanges {
                    project: self.key(project),
                    tasks: KeyedRows::default()
                        .reconcile(tasks.iter().map(|task| (task.id.clone(), task.clone())))
                        .expect("unique tasks"),
                    sprints: KeyedRows::default()
                        .reconcile(
                            sprints
                                .iter()
                                .map(|sprint| (sprint.id.clone(), sprint.clone())),
                        )
                        .expect("unique sprints"),
                    overlays: KeyedRows::default()
                        .reconcile(
                            self.overlays
                                .iter()
                                .filter(|(p, _)| p == project)
                                .map(|(_, overlay)| (overlay.task_id.clone(), overlay.clone())),
                        )
                        .expect("unique overlays"),
                    metadata_changed: false,
                }),
                ..StoreChanges::default()
            })));
        }
        events.extend(self.conversation_events());
        if let Some(settings) = &self.settings {
            events.push(Event::Settings(Ok(settings.clone())));
        }
        events
    }

    /// Each seeded conversation's first history page and its session, as the bootstrap
    /// delivers an accepted page with its decisions.
    pub fn conversation_events(&self) -> Vec<Event> {
        self.conversations
            .iter()
            .map(|(execution, rows, session)| {
                let history = KeyedRows::default()
                    .reconcile(rows.iter().map(|row| (row.key.clone(), row.clone())))
                    .expect("unique conversation rows");
                Event::Store(Box::new(StoreChanges {
                    history: Some((execution.clone(), history)),
                    decisions_changed: session.as_ref().map(|_| execution.clone()),
                    session: session.clone().map(Arc::new),
                    ..StoreChanges::default()
                }))
            })
            .collect()
    }

    /// A later board reply of `project` whose tasks are now `tasks`: the row changes from
    /// this seed's board to them, as the bootstrap delivers a refreshed board. Feed it
    /// after [`Seed::events`]; a task whose status moved it to another column crosses
    /// there on the Board. Tests and the board crossing demonstration use it; nothing in
    /// the app sends it.
    pub fn board_update(&self, project: &str, tasks: &[Task]) -> Event {
        let before = self
            .boards
            .iter()
            .find(|(id, ..)| id == project)
            .map(|(_, tasks, _)| tasks.clone())
            .unwrap_or_default();
        let mut rows = KeyedRows::default();
        rows.reconcile(before.into_iter().map(|task| (task.id.clone(), task)))
            .expect("unique tasks");
        let tasks = rows
            .reconcile(tasks.iter().map(|task| (task.id.clone(), task.clone())))
            .expect("unique tasks");
        Event::Store(Box::new(StoreChanges {
            board: Some(BoardChanges {
                project: self.key(project),
                tasks,
                sprints: KeyedRows::<SprintId, Sprint>::default()
                    .reconcile(std::iter::empty())
                    .expect("no sprints"),
                overlays: KeyedRows::<TaskId, TaskOverlay>::default()
                    .reconcile(std::iter::empty())
                    .expect("no overlays"),
                metadata_changed: false,
            }),
            ..StoreChanges::default()
        }))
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

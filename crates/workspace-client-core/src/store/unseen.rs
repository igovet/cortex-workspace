use super::selectors::{
    awaits_owner, decision_identity, decision_open, ColumnId, SideKeep, TaskView, WorkspaceIndex,
};
use super::sidebar_seen::{
    validate_snapshot, SidebarAvailability, SidebarEffect, CONCURRENCY, RETRY_MS, SIDEBAR_LIMIT,
};
use super::store::StoreSnapshot;
use crate::{
    diff::{ChangeSet, KeyedRows},
    model::*,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use workspace_protocol::sidebar::{identity, Mark, Snapshot};

pub const SEEN_CHANGES_LIMIT: usize = 1000;
pub const SEEN_PROJECTS_LIMIT: usize = 200;
pub const SEEN_DROPPED_LIMIT: usize = 10_000;

/// Existing desktop and phone revision code: UTF-16 code units, not UTF-8.
/// Null is distinct from an empty part. Format must not change.
pub fn state_code(parts: &[Option<&str>]) -> String {
    let (mut h1, mut h2): (u32, u32) = (0xdeadbeef, 0x41c6ce57);
    for unit in parts.iter().enumerate().flat_map(|(i, part)| {
        (i != 0)
            .then_some(1)
            .into_iter()
            .chain(part.unwrap_or("\0").encode_utf16())
    }) {
        h1 = (h1 ^ u32::from(unit)).wrapping_mul(2654435761);
        h2 = (h2 ^ u32::from(unit)).wrapping_mul(1597334677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507);
    h1 ^= (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507);
    h2 ^= (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    format!("{h2:08x}{h1:08x}")
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeenCode(pub String);

fn status_id(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Draft => "draft",
        TaskStatus::Working => "working",
        TaskStatus::NeedsYou => "needs_you",
        TaskStatus::Stopping => "stopping",
        TaskStatus::Paused => "paused",
        TaskStatus::Review => "review",
        TaskStatus::ReadyToMerge => "ready_to_merge",
        TaskStatus::Done => "done",
        TaskStatus::ClosedUnverified => "closed_unverified",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
    }
}

fn hold_kind(kind: QueueHoldKind) -> &'static str {
    match kind {
        QueueHoldKind::StartRefused => "start_refused",
        QueueHoldKind::Continuation => "continuation",
        QueueHoldKind::SettlementBlocked => "settlement_blocked",
        QueueHoldKind::OwnerIntegration => "owner_integration",
    }
}

pub fn task_change(
    view: &TaskView,
    decisions: &[Decision],
    conflict: Option<&str>,
) -> Option<SeenCode> {
    if view.unknown || view.column == ColumnId::Archive {
        return None;
    }
    let task = &view.task;
    let status = task.status?;
    let hold = view
        .sprint
        .as_ref()
        .filter(|s| s.run_mode != SprintRunMode::Manual)
        .and_then(|s| s.automatic_queue.as_ref())
        .filter(|hold| hold.needs_owner && hold.task_id.as_ref() == Some(&view.key.task_id))
        .map(|hold| {
            hold.hold_id
                .clone()
                .unwrap_or_else(|| format!("{}:{}", hold_kind(hold.kind), hold.code))
        });
    let execution = task.execution_id.as_ref().map(ExecutionId::as_str);
    if matches!(
        status,
        TaskStatus::Done
            | TaskStatus::ClosedUnverified
            | TaskStatus::Failed
            | TaskStatus::Cancelled
    ) {
        return Some(SeenCode(state_code(&[
            Some("ended"),
            Some(status_id(status)),
            execution,
            hold.as_deref(),
        ])));
    }
    if hold.is_none() && !awaits_owner(view) {
        return None;
    }
    // JavaScript sorts strings by UTF-16 units.
    let mut ids: Vec<_> = decisions
        .iter()
        .filter(|d| decision_open(d))
        .map(decision_identity)
        .collect();
    ids.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let reason = if ids.is_empty() {
        view.saved
            .as_ref()
            .and_then(|f| f.issue.as_deref())
            .or_else(|| task.projection.as_ref()?.wait_reason.as_deref())
    } else {
        None
    };
    let conflict = conflict.or_else(|| view.saved.as_ref()?.conflict.as_deref());
    let result = view
        .overlay
        .as_ref()
        .and_then(|overlay| overlay.result.as_ref())
        .map(|r| r.version.to_string());
    let accepted = view
        .overlay
        .as_ref()
        .and_then(|overlay| overlay.acceptance.as_ref())
        .map(|a| match &a.version {
            AcceptanceVersion::Exact(id) => id.clone(),
            AcceptanceVersion::Legacy(id) => id.to_string(),
        });
    Some(SeenCode(state_code(&[
        Some("asks"),
        Some(view.column.id()),
        Some(status_id(status)),
        execution,
        Some(&ids.join(",")),
        reason,
        Some(conflict.unwrap_or("none")),
        result.as_deref(),
        accepted.as_deref(),
        hold.as_deref(),
    ])))
}

pub fn sprint_change(
    sprint: &Sprint,
    decisions: &[Decision],
    asked: usize,
    failure_identity: Option<&str>,
) -> Option<SeenCode> {
    if let Some(failure) = failure_identity {
        return Some(SeenCode(state_code(&[Some("failed"), Some(failure)])));
    }
    let mut ids: Vec<_> = decisions
        .iter()
        .filter(|d| decision_open(d))
        .map(decision_identity)
        .collect();
    ids.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    if sprint.planning == SprintPlanning::Question || !ids.is_empty() {
        let planning = match sprint.planning {
            SprintPlanning::Planning => "planning",
            SprintPlanning::Question => "question",
            SprintPlanning::Ready => "ready",
            SprintPlanning::Created => "created",
            SprintPlanning::Cancelled => "cancelled",
        };
        return Some(SeenCode(state_code(&[
            Some("asks"),
            Some(planning),
            Some(&asked.to_string()),
            Some(&ids.join(",")),
        ])));
    }
    if sprint.planning == SprintPlanning::Ready {
        let version = sprint.plan.as_ref().map(|plan| plan.version.to_string());
        return Some(SeenCode(state_code(&[Some("plan"), version.as_deref()])));
    }
    (sprint.planning == SprintPlanning::Created && sprint.queue_state == QueueState::Complete)
        .then(|| SeenCode(state_code(&[Some("complete")])))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleRow {
    Task(TaskKey),
    Sprint(SprintKey),
    SprintBoard(SprintKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenRow {
    pub row: String,
    pub code: Option<SeenCode>,
    pub open: bool,
    pub finished: bool,
    /// When every listed task is read, the completed sprint is read too.
    /// Missing/unconfirmed members must not be inferred to have no change.
    pub finished_members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnseenInput {
    pub project: ProjectKey,
    pub settled: bool,
    pub rows: Vec<SeenRow>,
    pub visible: bool,
}

impl UnseenInput {
    pub fn project_rows(
        index: &WorkspaceIndex,
        state: &StoreSnapshot,
        key: &ProjectKey,
        open: Option<&VisibleRow>,
        visible: bool,
    ) -> Option<Self> {
        Self::collect_rows(index, state, key, open, visible, true)
    }

    /// The desktop follows only the visible conversation. Keep its persisted
    /// board marks independent of which conversations happen to be hydrated.
    pub fn board_rows(
        index: &WorkspaceIndex,
        state: &StoreSnapshot,
        key: &ProjectKey,
        open: Option<&VisibleRow>,
        visible: bool,
    ) -> Option<Self> {
        Self::collect_rows(index, state, key, open, visible, false)
    }

    fn collect_rows(
        index: &WorkspaceIndex,
        state: &StoreSnapshot,
        key: &ProjectKey,
        open: Option<&VisibleRow>,
        visible: bool,
        include_sessions: bool,
    ) -> Option<Self> {
        let summary = index.summaries.get(key)?;
        let cached = state.projects.get(key)?;
        let settled = summary.confirmed && !summary.offline;
        let mut rows = Vec::new();
        let decisions = |view: &TaskView| {
            if !include_sessions {
                return &[][..];
            }
            view.task
                .execution_id
                .as_ref()
                .and_then(|execution_id| {
                    cached.session(&ExecutionKey {
                        task: view.key.clone(),
                        execution_id: execution_id.clone(),
                    })
                })
                .map(|session| session.decisions.as_slice())
                .unwrap_or_default()
        };
        for view in &summary.views {
            if view.unknown {
                continue;
            }
            let code = task_change(view, decisions(view), None);
            rows.push(SeenRow {
                row: format!("t:{}", view.key.task_id),
                code: code.clone(),
                open: matches!(open, Some(VisibleRow::Task(v)) if v == &view.key),
                finished: view.column.finished(),
                finished_members: Vec::new(),
            });
            if let Some(sprint) = &view.sprint {
                let sprint_key = SprintKey {
                    project: key.clone(),
                    sprint_id: sprint.id.clone(),
                };
                rows.push(SeenRow {
                    row: format!("m:{}", view.key.task_id),
                    code: code.map(|code| {
                        SeenCode(state_code(&[Some(sprint.id.as_str()), Some(&code.0)]))
                    }),
                    open: matches!(open, Some(VisibleRow::SprintBoard(v)) if v == &sprint_key),
                    finished: false,
                    finished_members: Vec::new(),
                });
            }
        }
        for sprint in &summary.sprints {
            let facts = summary.planning_facts.get(&sprint.id);
            if facts.is_some_and(|facts| facts.deletion_pending) {
                continue;
            }
            let sprint_key = SprintKey {
                project: key.clone(),
                sprint_id: sprint.id.clone(),
            };
            let planning = sprint.planning_task_id.as_ref().and_then(|id| {
                index.planning.get(&TaskKey {
                    project: key.clone(),
                    task_id: id.clone(),
                })
            });
            let decisions = if matches!(
                sprint.planning,
                SprintPlanning::Created | SprintPlanning::Cancelled
            ) {
                &[][..]
            } else {
                planning.map_or(&[][..], |view| decisions(view))
            };
            let asked = facts.map_or(0, |f| f.question_count);
            let failure = facts.and_then(|f| {
                f.failure_at
                    .map(|at| at.to_string())
                    .or_else(|| f.failure_text.clone())
            });
            let finished = sprint.planning == SprintPlanning::Created
                && sprint.queue_state == QueueState::Complete;
            rows.push(SeenRow { row: format!("s:{}", sprint.id),
                code: sprint_change(sprint, decisions, asked, failure.as_deref()),
                open: matches!(open, Some(VisibleRow::Sprint(v) | VisibleRow::SprintBoard(v)) if v == &sprint_key),
                finished, finished_members: if finished { sprint.task_ids.iter().map(|id| format!("t:{id}")).collect() } else { Vec::new() },
            });
        }
        Some(Self {
            project: key.clone(),
            settled,
            rows,
            visible,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LegacyMark {
    row: String,
    project: String,
    code: String,
    summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Taken {
    project: String,
    dropped: BTreeSet<String>,
    lossy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LegacySeen {
    seen: Vec<LegacyMark>,
    projects: Vec<Taken>,
}

impl LegacySeen {
    /// Import explicitly supplied legacy storage, scoped by the caller to this machine.
    pub fn decode(text: &str) -> Self {
        if text.len() > 2 * 1024 * 1024 {
            return Self::default();
        }
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return Self::default();
        };
        let version = value["v"].as_u64();
        if !matches!(version, Some(2 | 3)) {
            return Self::default();
        }
        let mut out = Self::default();
        for row in last(&value["seen"], SEEN_CHANGES_LIMIT) {
            let Some([id, code, project]) = row.as_array().map(Vec::as_slice) else {
                continue;
            };
            let (Some(row), Some(code), Some(project)) =
                (id.as_str(), code.as_str(), project.as_str())
            else {
                continue;
            };
            if !valid_row(row)
                || row.starts_with("m:")
                || !(code.is_empty() || valid_code(code))
                || !identity(project)
            {
                continue;
            }
            out.set_mark(LegacyMark {
                row: row.into(),
                project: project.into(),
                code: code.into(),
                summary: None,
            });
        }
        for pair in last(&value["summaries"], SEEN_CHANGES_LIMIT) {
            let Some([row, code]) = pair.as_array().map(Vec::as_slice) else {
                continue;
            };
            let (Some(row), Some(code)) = (row.as_str(), code.as_str()) else {
                continue;
            };
            if let Some(mark) = out
                .seen
                .iter_mut()
                .find(|mark| mark.row == row && row.starts_with("t:") && valid_code(code))
            {
                mark.summary = Some(code.into());
            }
        }
        if version == Some(3) {
            for entry in last(&value["projects"], SEEN_PROJECTS_LIMIT) {
                let Some([id, codes, lossy]) = entry.as_array().map(Vec::as_slice) else {
                    continue;
                };
                let (Some(project), Some(codes), Some(lossy)) =
                    (id.as_str(), codes.as_str(), lossy.as_u64())
                else {
                    continue;
                };
                if !identity(project)
                    || lossy > 1
                    || codes.len() % 8 != 0
                    || !codes.bytes().all(hex)
                {
                    continue;
                }
                let dropped = codes
                    .as_bytes()
                    .chunks_exact(8)
                    .map(|code| std::str::from_utf8(code).expect("ASCII").to_owned())
                    .collect();
                out.set_project(Taken {
                    project: project.into(),
                    dropped,
                    lossy: lossy == 1,
                });
            }
        }
        out.bound_dropped();
        out
    }

    pub fn encode(&self) -> String {
        json!({
            "v":3,
            "seen": self.seen.iter().map(|mark| [&mark.row, &mark.code, &mark.project]).collect::<Vec<_>>(),
            "summaries": self.seen.iter().filter_map(|m| Some([&m.row, m.summary.as_ref()?])).collect::<Vec<_>>(),
            "projects": self.projects.iter().map(|p| (&p.project, p.dropped.iter().cloned().collect::<String>(), usize::from(p.lossy))).collect::<Vec<_>>(),
        }).to_string()
    }

    fn set_mark(&mut self, mark: LegacyMark) {
        self.seen
            .retain(|old| !(old.row == mark.row && old.project == mark.project));
        self.seen.push(mark);
    }

    fn mark(&self, project: &str, row: &str) -> Option<&LegacyMark> {
        self.seen
            .iter()
            .find(|mark| mark.project == project && mark.row == row)
    }

    fn set_project(&mut self, entry: Taken) {
        self.projects
            .retain(|project| project.project != entry.project);
        self.projects.push(entry);
    }

    fn taken(&self, project: &str) -> Option<&Taken> {
        self.projects.iter().find(|entry| entry.project == project)
    }

    fn bound_dropped(&mut self) {
        let mut count: usize = self.projects.iter().map(|p| p.dropped.len()).sum();
        while count > SEEN_DROPPED_LIMIT {
            let Some(p) = self.projects.iter_mut().max_by_key(|p| p.dropped.len()) else {
                break;
            };
            count -= p.dropped.len();
            p.dropped.clear();
            p.lossy = true;
        }
    }

    fn bounded(&self, pending: &BTreeSet<(String, String)>) -> Self {
        let mut out = self.clone();
        let mut rows: Vec<_> = out.seen.drain(..).collect();
        rows.sort_by_key(|mark| pending.contains(&(mark.project.clone(), mark.row.clone())));
        if rows.len() > SEEN_CHANGES_LIMIT {
            let remove = rows.len() - SEEN_CHANGES_LIMIT;
            for mark in rows.drain(..remove) {
                if let Some(project) = out.projects.iter_mut().find(|p| p.project == mark.project) {
                    project.dropped.insert(row_code(&mark.row));
                }
            }
        }
        out.seen = rows;
        let excess = out.projects.len().saturating_sub(SEEN_PROJECTS_LIMIT);
        out.projects.drain(..excess);
        out.bound_dropped();
        out
    }
}

fn last(value: &Value, limit: usize) -> &[Value] {
    value
        .as_array()
        .map_or(&[], |rows| &rows[rows.len().saturating_sub(limit)..])
}
fn hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}
fn valid_code(code: &str) -> bool {
    code.len() == 16 && code.bytes().all(hex)
}
fn valid_row(row: &str) -> bool {
    row.split_once(':')
        .is_some_and(|(k, id)| matches!(k, "t" | "m" | "s") && identity(id))
}
fn row_code(row: &str) -> String {
    state_code(&[Some("row"), Some(row)])[..8].to_owned()
}

type MarkId = (String, String);
fn mark_id(mark: &Mark) -> MarkId {
    (mark.row.clone(), mark.code.clone())
}

struct Flight {
    correlation: u64,
    sent: Option<Vec<Mark>>,
}

#[derive(Default)]
struct Shared {
    initialized: Option<bool>,
    saved: BTreeSet<MarkId>,
    pending: Vec<Mark>,
    baseline: Option<Vec<Mark>>,
    migrating: Vec<Mark>,
    dirty: bool,
    flight: Option<Flight>,
    retry_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnseenKey {
    pub project: ProjectKey,
    pub row: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnseenRow {
    pub unseen: bool,
    pub keep: bool,
}

#[derive(Default)]
pub struct UnseenState {
    machines: BTreeMap<MachineId, SidebarAvailability>,
    legacy: BTreeMap<MachineId, LegacySeen>,
    local_taken: BTreeSet<ProjectKey>,
    migrated: BTreeSet<ProjectKey>,
    shared: BTreeMap<ProjectKey, Shared>,
    opened: BTreeSet<UnseenKey>,
    shown: KeyedRows<UnseenKey, UnseenRow>,
    inputs: BTreeMap<ProjectKey, UnseenInput>,
    next_correlation: u64,
}

pub type UnseenEffect = SidebarEffect;

impl UnseenState {
    pub fn set_availability(&mut self, machine: MachineId, value: SidebarAvailability) {
        if self.machines.insert(machine.clone(), value) != Some(value)
            && value == SidebarAvailability::Shared
        {
            self.invalidate(&machine, None);
        }
    }

    pub fn set_legacy(&mut self, machine: MachineId, value: LegacySeen) {
        self.legacy.insert(machine, value);
    }

    pub fn migration_confirmed(&mut self, project: ProjectKey) {
        self.migrated.insert(project);
    }

    pub fn legacy(&self, machine: &MachineId) -> Option<LegacySeen> {
        let pending: BTreeSet<_> = self
            .shown
            .rows()
            .iter()
            .filter(|(key, row)| &key.project.machine_id == machine && row.unseen)
            .map(|(key, _)| (key.project.project_id.to_string(), key.row.clone()))
            .collect();
        self.legacy.get(machine).map(|seen| seen.bounded(&pending))
    }

    pub fn invalidate(&mut self, machine: &MachineId, project: Option<&ProjectId>) {
        for (key, held) in &mut self.shared {
            if &key.machine_id == machine && project.is_none_or(|id| &key.project_id == id) {
                held.dirty = true;
            }
        }
    }

    pub fn reconnect(&mut self, machine: &MachineId) {
        for (key, held) in &mut self.shared {
            if &key.machine_id == machine {
                held.dirty = true;
                held.flight = None;
                held.retry_after = None;
            }
        }
    }

    pub fn update(&mut self, mut input: UnseenInput) -> ChangeSet<UnseenKey, UnseenRow> {
        let mut known = HashSet::new();
        input.rows.retain(|row| {
            valid_row(&row.row)
                && row.code.as_ref().is_none_or(|code| valid_code(&code.0))
                && known.insert(row.row.clone())
        });
        self.inputs.insert(input.project.clone(), input);
        self.reconcile()
    }

    pub fn remove(&mut self, key: &ProjectKey) -> ChangeSet<UnseenKey, UnseenRow> {
        self.inputs.remove(key);
        self.shared.remove(key);
        self.local_taken.remove(key);
        self.opened.retain(|row| &row.project != key);
        self.reconcile()
    }

    pub fn rows(&self) -> &KeyedRows<UnseenKey, UnseenRow> {
        &self.shown
    }

    /// Reads are visibility-sensitive. Owner opens may send an exact mark even
    /// with the sidebar closed. After a lost write, read first before retrying.
    pub fn poll(&mut self, now_ms: u64, sidebar_visible: bool) -> Vec<SidebarEffect> {
        let mut effects = Vec::new();
        let mut count = self
            .shared
            .values()
            .filter(|held| held.flight.is_some())
            .count();
        for (key, held) in &mut self.shared {
            if count >= CONCURRENCY {
                break;
            }
            if self.machines.get(&key.machine_id) != Some(&SidebarAvailability::Shared)
                || !self.inputs.get(key).is_some_and(|input| input.settled)
                || held.flight.is_some()
                || held.retry_after.is_some_and(|deadline| deadline > now_ms)
            {
                continue;
            }
            if held.dirty && sidebar_visible {
                let correlation = allocate(&mut self.next_correlation);
                held.flight = Some(Flight {
                    correlation,
                    sent: None,
                });
                held.dirty = false;
                effects.push(SidebarEffect::Read {
                    project: key.clone(),
                    correlation,
                });
            } else {
                if held.initialized.is_none()
                    || held.dirty && held.retry_after.is_some()
                    || !sidebar_visible
                        && held.pending.is_empty()
                        && (held.dirty || held.baseline.is_some())
                {
                    continue;
                }
                let mut unique = BTreeSet::new();
                let sent: Vec<_> = held
                    .migrating
                    .iter()
                    .chain(&held.pending)
                    .filter(|m| {
                        let id = mark_id(m);
                        !held.saved.contains(&id) && unique.insert(id)
                    })
                    .take(SIDEBAR_LIMIT)
                    .cloned()
                    .collect();
                let ids: BTreeSet<_> = sent.iter().map(mark_id).collect();
                let baseline = if held.initialized == Some(false) && sidebar_visible {
                    held.baseline.as_ref().map(|marks| {
                        marks
                            .iter()
                            .filter(|mark| !ids.contains(&mark_id(mark)))
                            .take(SIDEBAR_LIMIT - sent.len())
                            .cloned()
                            .collect()
                    })
                } else {
                    None
                };
                if sent.is_empty() && baseline.is_none() {
                    continue;
                }
                let correlation = allocate(&mut self.next_correlation);
                held.flight = Some(Flight {
                    correlation,
                    sent: Some(sent.clone()),
                });
                effects.push(SidebarEffect::Mark {
                    project: key.clone(),
                    correlation,
                    baseline,
                    marks: sent,
                });
            }
            count += 1;
        }
        effects
    }

    pub fn settle(
        &mut self,
        project: &ProjectKey,
        correlation: u64,
        result: Result<Snapshot, &'static str>,
        now_ms: u64,
    ) -> (ChangeSet<UnseenKey, UnseenRow>, Vec<SidebarEffect>) {
        let Some(held) = self.shared.get_mut(project) else {
            return (ChangeSet::default(), Vec::new());
        };
        if held
            .flight
            .as_ref()
            .is_none_or(|flight| flight.correlation != correlation)
        {
            return (ChangeSet::default(), Vec::new());
        }
        let flight = held.flight.take().expect("checked correlation");
        let done = result.and_then(|snapshot| {
            validate_snapshot(&snapshot)?;
            Ok(snapshot)
        });
        let mut effects = Vec::new();
        match done {
            Ok(snapshot) => {
                held.retry_after = None;
                held.initialized = Some(snapshot.initialized);
                held.saved = snapshot.marks.iter().map(mark_id).collect();
                let sent: BTreeSet<_> = flight
                    .sent
                    .into_iter()
                    .flatten()
                    .map(|mark| mark_id(&mark))
                    .collect();
                held.pending
                    .retain(|m| !held.saved.contains(&mark_id(m)) && !sent.contains(&mark_id(m)));
                if !held.migrating.is_empty()
                    && held
                        .migrating
                        .iter()
                        .all(|m| held.saved.contains(&mark_id(m)) || sent.contains(&mark_id(m)))
                {
                    held.migrating.clear();
                    self.migrated.insert(project.clone());
                    effects.push(SidebarEffect::MigrationConfirmed(project.clone()));
                }
            }
            Err(_) => {
                held.dirty = true;
                held.retry_after = Some(now_ms.saturating_add(RETRY_MS));
            }
        }
        (self.reconcile(), effects)
    }

    fn reconcile(&mut self) -> ChangeSet<UnseenKey, UnseenRow> {
        let mut rows = Vec::new();
        for (key, input) in &self.inputs {
            let mode = self
                .machines
                .get(&key.machine_id)
                .copied()
                .unwrap_or_default();
            if !input.settled || mode == SidebarAvailability::Pending {
                continue;
            }
            let project = key.project_id.as_str();
            let legacy = self.legacy.entry(key.machine_id.clone()).or_default();
            match mode {
                SidebarAvailability::Pending => unreachable!(),
                SidebarAvailability::Legacy => {
                    let first = !self.local_taken.contains(key);
                    let live: BTreeSet<_> = input.rows.iter().map(|row| row.row.as_str()).collect();
                    legacy
                        .seen
                        .retain(|mark| mark.project != project || live.contains(mark.row.as_str()));
                    for row in input.rows.iter().filter(|row| !row.row.starts_with("m:")) {
                        let code = row.code.as_ref().map_or("", |code| code.0.as_str());
                        let read = locally_read(legacy, project, &row.row, code, !first);
                        let children_read = members_read(row, input, |child, code| {
                            locally_read(legacy, project, child, code, !first)
                        });
                        let open = input.visible && (row.open || children_read);
                        let row_key = UnseenKey {
                            project: key.clone(),
                            row: row.row.clone(),
                        };
                        let unseen = !code.is_empty() && !read;
                        if unseen && open {
                            self.opened.insert(row_key.clone());
                        }
                        if !open {
                            self.opened.remove(&row_key);
                        }
                        if open || code.is_empty() || legacy.mark(project, &row.row).is_none() {
                            let old = legacy.mark(project, &row.row);
                            let next = if !unseen || open {
                                code
                            } else {
                                old.map_or("", |old| old.code.as_str())
                            };
                            if old.is_none_or(|old| old.code != next) {
                                legacy.set_mark(LegacyMark {
                                    row: row.row.clone(),
                                    project: project.into(),
                                    code: next.into(),
                                    summary: None,
                                });
                            }
                        }
                        rows.push((
                            row_key.clone(),
                            UnseenRow {
                                unseen: unseen && !open,
                                keep: row.finished && (unseen || self.opened.contains(&row_key)),
                            },
                        ));
                    }
                    for row in input.rows.iter().filter(|row| row.row.starts_with("m:")) {
                        let task_row = format!("t:{}", &row.row[2..]);
                        let task_unseen = rows
                            .iter()
                            .rev()
                            .find(|(k, _)| k.project == *key && k.row == task_row)
                            .is_some_and(|(_, row)| row.unseen);
                        if let Some(mark) = legacy
                            .seen
                            .iter_mut()
                            .find(|m| m.project == project && m.row == task_row)
                        {
                            let code = row.code.as_ref().map(|code| &code.0);
                            if input.visible && row.open && task_unseen {
                                mark.summary = code.cloned();
                            } else if mark.summary.as_ref() != code || !task_unseen {
                                mark.summary = None;
                            }
                            rows.push((
                                UnseenKey {
                                    project: key.clone(),
                                    row: row.row.clone(),
                                },
                                UnseenRow {
                                    unseen: task_unseen
                                        && code.is_some()
                                        && code != mark.summary.as_ref(),
                                    keep: false,
                                },
                            ));
                        }
                    }
                    if first {
                        self.local_taken.insert(key.clone());
                        legacy.set_project(Taken {
                            project: project.into(),
                            dropped: BTreeSet::new(),
                            lossy: false,
                        });
                    }
                }
                SidebarAvailability::Shared => {
                    let held = self.shared.entry(key.clone()).or_insert_with(|| Shared {
                        dirty: true,
                        ..Default::default()
                    });
                    let mut baseline = Vec::new();
                    for row in &input.rows {
                        let Some(code) = row.code.as_ref() else {
                            continue;
                        };
                        let mark = Mark {
                            row: row.row.clone(),
                            code: code.0.clone(),
                        };
                        let row_key = UnseenKey {
                            project: key.clone(),
                            row: row.row.clone(),
                        };
                        let summary = row.row.strip_prefix("m:").map(|id| format!("t:{id}"));
                        let same = legacy
                            .mark(project, summary.as_ref().unwrap_or(&row.row))
                            .is_some_and(|m| {
                                if summary.is_some() {
                                    m.summary.as_ref() == Some(&code.0)
                                } else {
                                    m.code == code.0
                                }
                            });
                        if held.initialized.is_some()
                            && same
                            && !self.migrated.contains(key)
                            && !held.migrating.iter().any(|m| m == &mark)
                        {
                            held.migrating.push(mark.clone());
                        }
                        if held.initialized == Some(false)
                            && summary.is_none()
                            && locally_read(legacy, project, &row.row, &code.0, false)
                        {
                            baseline.push(mark.clone());
                        }
                        let seen = |row: &str, code: &str| {
                            held.saved.contains(&(row.to_owned(), code.to_owned()))
                                || held.pending.iter().any(|m| m.row == row && m.code == code)
                        };
                        let children_read =
                            held.initialized == Some(true) && members_read(row, input, seen);
                        let open = input.visible && (row.open || children_read);
                        let unread = held.initialized == Some(true) && !seen(&row.row, &code.0);
                        if open && !seen(&row.row, &code.0) {
                            held.pending.push(mark);
                            if unread && summary.is_none() {
                                self.opened.insert(row_key.clone());
                            }
                        }
                        if !open {
                            self.opened.remove(&row_key);
                        }
                        let task_seen = summary.as_ref().is_some_and(|task| {
                            input
                                .rows
                                .iter()
                                .find(|row| &row.row == task)
                                .is_some_and(|task| {
                                    task.code.as_ref().is_some_and(|code| {
                                        held.saved.contains(&(task.row.clone(), code.0.clone()))
                                            || held
                                                .pending
                                                .iter()
                                                .any(|m| m.row == task.row && m.code == code.0)
                                    })
                                })
                        });
                        rows.push((
                            row_key.clone(),
                            UnseenRow {
                                unseen: unread && !task_seen && !open,
                                keep: row.finished && (unread || self.opened.contains(&row_key)),
                            },
                        ));
                    }
                    held.baseline = (held.initialized == Some(false)).then_some(baseline);
                }
            }
        }
        self.shown
            .reconcile(rows)
            .expect("scoped unique sidebar keys")
    }
}

fn locally_read(
    legacy: &LegacySeen,
    project: &str,
    row: &str,
    code: &str,
    taken_this_run: bool,
) -> bool {
    if let Some(saved) = legacy.mark(project, row) {
        return saved.code == code;
    }
    if taken_this_run {
        return false;
    }
    legacy
        .taken(project)
        .is_none_or(|p| p.lossy || p.dropped.contains(&row_code(row)))
}

fn members_read(row: &SeenRow, input: &UnseenInput, seen: impl Fn(&str, &str) -> bool) -> bool {
    !row.finished_members.is_empty()
        && row.finished_members.iter().all(|id| {
            input
                .rows
                .iter()
                .find(|row| &row.row == id)
                .is_some_and(|child| child.code.as_ref().is_none_or(|c| seen(id, &c.0)))
        })
}

fn allocate(correlation: &mut u64) -> u64 {
    *correlation = correlation
        .checked_add(1)
        .expect("sidebar correlation exhausted");
    *correlation
}

impl SideKeep for UnseenState {
    fn task(&self, view: &TaskView) -> bool {
        self.shown
            .get(&UnseenKey {
                project: view.key.project.clone(),
                row: format!("t:{}", view.key.task_id),
            })
            .is_some_and(|row| row.keep)
    }
    fn sprint(&self, key: &SprintKey) -> bool {
        self.shown
            .get(&UnseenKey {
                project: key.project.clone(),
                row: format!("s:{}", key.sprint_id),
            })
            .is_some_and(|row| row.keep)
    }
}

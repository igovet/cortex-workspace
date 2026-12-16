//! Committed attempt bindings and result receipts for native sessions.

use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::store::{
    file_state::{generation, log},
    Store,
};
use crate::{
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const STORAGE: CoreError = CoreError::Refused("unsupported_storage");
const INVALID_BINDING: CoreError = CoreError::Refused("native_activity_binding_invalid");

type DisplayBinding = (String, String, String, Option<String>);

struct Channel {
    id: String,
    worker: bool,
    attempt: Option<String>,
    epoch: i64,
    revoked: bool,
}

struct Provision {
    assignment: String,
    role: String,
    channel: String,
    attempt: Option<String>,
    session: Option<String>,
    epoch: i64,
}

struct Node {
    assignment: String,
    stage: String,
    revision: i64,
    running_without_result: bool,
}

#[derive(Default)]
pub(super) struct AssignmentRows {
    owners: BTreeMap<i64, OwnerEpoch>,
    channels: BTreeMap<i64, Channel>,
    provisions: BTreeMap<i64, Provision>,
    nodes: BTreeMap<i64, Node>,
    tasks: BTreeMap<i64, (i64, String)>,
    stops: std::collections::BTreeSet<i64>,
    integration_candidates: std::collections::BTreeSet<i64>,
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(STORAGE)
    }

    fn optional_text(&self, name: &str) -> CoreResult<Option<&str>> {
        match self.get(name)? {
            Cell::Text(text) => Ok(Some(text)),
            Cell::Null => Ok(None),
            _ => Err(STORAGE),
        }
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        self.optional_text(name)?.ok_or(STORAGE)
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(STORAGE),
        }
    }
}

fn selected(table: &str) -> bool {
    matches!(
        table,
        "task_owners"
            | "assignment_worktrees"
            | "trusted_channels"
            | "delegation_provisioning"
            | "runtime_nodes"
            | "runtime_tasks"
            | "task_stopped"
    )
}

impl AssignmentRows {
    pub(super) fn observe(&mut self, task: &str, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(task, table, Fields(columns, row))?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if selected(table) => {
                self.remove(table, touched)?;
                for row in *rows {
                    self.insert(task, table, Fields(columns, row))?;
                }
            }
            Change::Delta { .. } | Change::Sequences(_) | Change::Activity(_) => {}
        }
        Ok(())
    }

    fn insert(&mut self, task: &str, table: &str, fields: Fields<'_>) -> CoreResult<()> {
        if !selected(table) || fields.text("task_id")? != task {
            return Ok(());
        }
        let rowid = fields.integer("rowid")?;
        let duplicate = match table {
            "task_owners" => self
                .owners
                .insert(
                    rowid,
                    OwnerEpoch {
                        owner: fields.text("owner_ref")?.to_owned(),
                        epoch: fields.integer("epoch")?,
                    },
                )
                .is_some(),
            "trusted_channels" => self
                .channels
                .insert(
                    rowid,
                    Channel {
                        id: fields.text("channel_id")?.to_owned(),
                        worker: fields.text("role")? == "worker",
                        attempt: fields.optional_text("attempt_id")?.map(str::to_owned),
                        epoch: fields.integer("owner_epoch")?,
                        revoked: fields.optional_text("revoked_at")?.is_some(),
                    },
                )
                .is_some(),
            "delegation_provisioning" => {
                let Some(channel) = fields.optional_text("channel_id")? else {
                    return Ok(());
                };
                self.provisions
                    .insert(
                        rowid,
                        Provision {
                            assignment: fields.text("idempotency_key")?.to_owned(),
                            role: fields.text("role_id")?.to_owned(),
                            channel: channel.to_owned(),
                            attempt: fields.optional_text("attempt_id")?.map(str::to_owned),
                            session: fields
                                .optional_text("engine_session_ref")?
                                .map(str::to_owned),
                            epoch: fields.integer("owner_epoch")?,
                        },
                    )
                    .is_some()
            }
            "runtime_nodes" => {
                let Some(assignment) = fields.optional_text("assignment_ref")? else {
                    return Ok(());
                };
                self.nodes
                    .insert(
                        rowid,
                        Node {
                            assignment: assignment.to_owned(),
                            stage: fields.text("stage")?.to_owned(),
                            revision: fields.integer("revision")?,
                            running_without_result: fields.text("status")? == "running"
                                && matches!(fields.get("result_json")?, Cell::Null),
                        },
                    )
                    .is_some()
            }
            "runtime_tasks" => self
                .tasks
                .insert(
                    rowid,
                    (
                        fields.integer("revision")?,
                        fields.text("state")?.to_owned(),
                    ),
                )
                .is_some(),
            "task_stopped" => !self.stops.insert(rowid),
            "assignment_worktrees" => {
                matches!(fields.text("state")?, "bound" | "integrating")
                    && !self.integration_candidates.insert(rowid)
            }
            _ => unreachable!(),
        };
        if duplicate {
            return Err(STORAGE);
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, keys: &[Record]) -> CoreResult<()> {
        for key in keys {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(STORAGE);
            };
            match table {
                "task_owners" => {
                    self.owners.remove(key);
                }
                "trusted_channels" => {
                    self.channels.remove(key);
                }
                "delegation_provisioning" => {
                    self.provisions.remove(key);
                }
                "runtime_nodes" => {
                    self.nodes.remove(key);
                }
                "runtime_tasks" => {
                    self.tasks.remove(key);
                }
                "task_stopped" => {
                    self.stops.remove(key);
                }
                "assignment_worktrees" => {
                    self.integration_candidates.remove(key);
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    fn worker_launch_is_current(&self, assignment: &str) -> bool {
        self.stops.is_empty()
            && self.tasks.values().any(|(revision, state)| {
                self.nodes.values().any(|node| {
                    node.assignment == assignment
                        && node.revision == *revision
                        && node.running_without_result
                        && matches!(
                            (state.as_str(), node.stage.as_str()),
                            ("EXECUTING", "execution" | "outcome_review") | ("REVIEWING", "review")
                        )
                })
            })
    }

    pub(super) fn display_binding(
        &self,
        task: &str,
        channel: &str,
        session: &str,
    ) -> CoreResult<DisplayBinding> {
        let mut channels = self.channels.values().filter(|row| row.id == channel);
        let row = channels.next().ok_or(INVALID_BINDING)?;
        let attempt = row.attempt.as_deref().ok_or(INVALID_BINDING)?;
        if channels.next().is_some()
            || self.owners.len() != 1
            || self.owners.values().next().map(|owner| owner.epoch) != Some(row.epoch)
        {
            return Err(INVALID_BINDING);
        }
        let mut provisions = self.provisions.values().filter(|p| {
            p.channel == channel
                && p.attempt.as_deref() == Some(attempt)
                && p.session.as_deref() == Some(session)
                && p.epoch == row.epoch
        });
        let provision = provisions.next().ok_or(INVALID_BINDING)?;
        if provisions.next().is_some() {
            return Err(INVALID_BINDING);
        }
        let mut stages = self
            .nodes
            .values()
            .filter(|node| node.assignment == provision.assignment);
        let stage = stages.next().map(|node| node.stage.clone());
        if stages.next().is_some() {
            return Err(INVALID_BINDING);
        }
        Ok((
            task.to_owned(),
            attempt.to_owned(),
            provision.role.clone(),
            stage,
        ))
    }
}

/// Keeps selected assignment metadata for one observed task.
#[derive(Default)]
pub(in crate::store::file_state) struct AssignmentReader {
    key: Option<(PathBuf, String, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    rows: AssignmentRows,
    receipt: Option<ReceiptRows>,
}

impl AssignmentReader {
    fn refresh(
        &mut self,
        root: &Path,
        id: &str,
        checkout: &str,
        task: &str,
        request: Option<&str>,
    ) -> CoreResult<()> {
        if !self
            .key
            .as_ref()
            .is_some_and(|(r, g, c, t)| r == root && g == id && c == checkout && t == task)
            || request
                .is_some_and(|key| self.receipt.as_ref().map(|r| r.request.as_str()) != Some(key))
        {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                id.to_owned(),
                checkout.to_owned(),
                task.to_owned(),
            ));
            self.receipt = request.map(|request| ReceiptRows {
                request: request.to_owned(),
                rows: BTreeMap::new(),
            });
        }
        let next = scan_changes(root, id, &self.cursor, &mut self.binding, |change| {
            self.rows.observe(task, &change)?;
            if let Some(receipt) = &mut self.receipt {
                receipt.observe(task, &change)?;
            }
            Ok(())
        })?;
        match next {
            Some(next) => {
                self.binding.validate(checkout)?;
                self.cursor.advance(next);
            }
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }
}

impl Store {
    /// Return the execution preflight only when the file snapshot decides it.
    /// A bound checkout needs the full disposition rules. Continuation holds
    /// are restricted to RECOVERING and cannot coexist with EXECUTING.
    pub fn file_execution_ready(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Option<bool>> {
        Ok(self
            .read_assignment_rows(task, None, |rows, _| {
                if rows.owners.len() != 1 || rows.owners.values().next() != Some(owner) {
                    return Err(CoreError::Refused("stale_owner"));
                }
                let (current, state) = rows
                    .tasks
                    .values()
                    .next()
                    .ok_or(CoreError::Refused("unknown_task"))?;
                if rows.tasks.len() != 1 {
                    return Err(STORAGE);
                }
                Ok(if *current != revision || state != "EXECUTING" {
                    Some(false)
                } else if rows.integration_candidates.is_empty() {
                    Some(true)
                } else {
                    None
                })
            })?
            .flatten())
    }

    /// Recheck a waiting worker against the committed owner and running claim.
    /// Booking still repeats the check in its write transaction.
    pub fn check_worker_launch(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        assignment: &str,
    ) -> CoreResult<()> {
        if self
            .read_assignment_rows(task, None, |rows, _| {
                if rows.owners.len() != 1 || rows.owners.values().next() != Some(owner) {
                    return Err(CoreError::Refused("stale_owner"));
                }
                worker_launch_status(rows.worker_launch_is_current(assignment))
            })?
            .is_some()
        {
            return Ok(());
        }
        self.read(|db| {
            ownership::check_tx(db, task, owner)?;
            Self::check_worker_launch_tx(db, task, assignment)
        })
    }

    /// Check the current claim inside a reservation transaction.
    pub fn check_worker_launch_tx(
        db: &rusqlite::Connection,
        task: &str,
        assignment: &str,
    ) -> CoreResult<()> {
        let current = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision
             AND n.status='running' AND n.result_json IS NULL
             AND ((t.state='EXECUTING' AND n.stage IN ('execution','outcome_review'))
                 OR (t.state='REVIEWING' AND n.stage='review'))
             AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=n.task_id))",
            (task, assignment),
            |row| row.get::<_, bool>(0),
        )?;
        worker_launch_status(current)
    }

    pub fn worker_authority_revoked(&self, task: &str, channel: &str) -> CoreResult<bool> {
        if !task.is_empty() {
            if let Some(revoked) = self.read_assignment_rows(task, None, |rows, _| {
                Ok(rows.channels.values().any(|row| {
                    row.worker
                        && row.id == channel
                        && (row.revoked
                            || !rows.owners.values().any(|owner| owner.epoch == row.epoch))
                }))
            })? {
                return Ok(revoked);
            }
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trusted_channels c LEFT JOIN task_owners o
                 ON o.task_id=c.task_id WHERE c.channel_id=? AND c.role='worker'
                 AND (c.revoked_at IS NOT NULL OR o.epoch IS NOT c.owner_epoch))",
                [channel],
                |row| row.get(0),
            )?)
        })
    }

    /// On a late engine signal, identify a retired channel still owned by
    /// the task's current epoch and tied to the exact engine session.
    pub fn native_session_retired(
        &self,
        task: &str,
        channel: &str,
        session: &str,
    ) -> CoreResult<bool> {
        if let Some(retired) = self.read_assignment_rows(task, None, |rows, _| {
            Ok(rows.channels.values().any(|row| {
                row.id == channel
                    && row.revoked
                    && row.attempt.is_some()
                    && rows.owners.values().any(|owner| owner.epoch == row.epoch)
                    && rows.provisions.values().any(|p| {
                        p.channel == channel
                            && p.attempt == row.attempt
                            && p.session.as_deref() == Some(session)
                    })
            }))
        })? {
            return Ok(retired);
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trusted_channels c
                 JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
                 JOIN delegation_provisioning p ON p.task_id=c.task_id
                    AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
                 WHERE c.task_id=? AND c.channel_id=? AND p.engine_session_ref=?
                   AND c.revoked_at IS NOT NULL)",
                (task, channel, session),
                |r| r.get(0),
            )?)
        })
    }

    /// Resolve the exact native display attempt against the committed
    /// generation. Final activity can arrive after channel revocation.
    /// Returns None only when the store uses the legacy format.
    pub fn file_display_binding(
        &self,
        task: &str,
        channel: &str,
        engine_session: &str,
    ) -> CoreResult<Option<DisplayBinding>> {
        self.read_assignment_rows(task, None, |rows, _| {
            rows.display_binding(task, channel, engine_session)
        })
    }

    fn read_assignment_rows<T>(
        &self,
        task: &str,
        request: Option<&str>,
        read: impl FnOnce(&AssignmentRows, Option<&ReceiptRows>) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .and_then(|position| {
                let slot = position
                    .assignments
                    .iter()
                    .position(|reader| reader.key.as_ref().is_some_and(|(_, _, _, t)| t == task))?;
                position.assignments.remove(slot)
            })
            .unwrap_or_default();
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        reader.refresh(&self.key.directory(), &id, checkout, task, request)?;
        let result = read(&reader.rows, reader.receipt.as_ref());
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|position| position.id == id)
        {
            // Alternating active tasks should not replay each other's journals.
            // Oversized replies are returned but never retained in the cache.
            if reader.receipt.as_ref().is_some_and(|r| {
                r.rows.values().map(|(_, raw)| raw.len()).sum::<usize>() > 128 * 1024
            }) {
                reader.receipt = None;
            }
            if !position.assignments.iter().any(|r| r.key == reader.key) {
                position.assignments.push_front(reader);
                position.assignments.truncate(4);
            }
        }
        result.map(Some)
    }
}

impl Store {
    /// Read a retained result receipt, authorizing the owner and joining the
    /// assignment and channel in the same committed view.
    pub fn native_result_receipt(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        assignment: &str,
        request: &str,
    ) -> CoreResult<Option<Value>> {
        if let Some(result) =
            self.read_assignment_rows(task, Some(request), |assignments, receipt| {
                if assignments.owners.len() != 1
                    || assignments.owners.values().next() != Some(owner)
                {
                    return Err(CoreError::Refused("stale_owner"));
                }
                let mut matches =
                    receipt
                        .ok_or(STORAGE)?
                        .rows
                        .values()
                        .filter_map(|(actor, raw)| {
                            (assignments.channels.values().any(|row| row.id == *actor)
                                && assignments
                                    .provisions
                                    .values()
                                    .any(|p| p.channel == *actor && p.assignment == assignment))
                            .then_some(raw.as_str())
                        });
                result_receipt(matches.next(), matches.next().is_some())
            })?
        {
            return Ok(result);
        }
        self.read(|db| {
            ownership::check_tx(db, task, owner)?;
            let mut query = db.prepare(
                "SELECT r.result_json FROM runtime_requests r
                 JOIN trusted_channels c ON c.channel_id=r.actor AND c.task_id=r.task_id
                 JOIN delegation_provisioning p ON p.channel_id=c.channel_id AND p.task_id=c.task_id
                 WHERE r.task_id=? AND p.idempotency_key=? AND r.request_key=?
                   AND r.operation='result_submit' LIMIT 2",
            )?;
            let mut rows =
                query.query_map((task, assignment, request), |r| r.get::<_, String>(0))?;
            let raw = rows.next().transpose()?;
            result_receipt(raw.as_deref(), rows.next().transpose()?.is_some())
        })
    }
}

/// Keep receipts for one requested key in the same committed view as the
/// owner and assignment bindings. A different key starts a fresh scan.
struct ReceiptRows {
    request: String,
    rows: BTreeMap<i64, (String, String)>,
}

impl ReceiptRows {
    fn insert(&mut self, task: &str, fields: Fields<'_>) -> CoreResult<()> {
        if fields.text("task_id")? == task
            && fields.text("operation")? == "result_submit"
            && fields.text("request_key")? == self.request
        {
            let key = fields.integer("rowid")?;
            let receipt = (
                fields.text("actor")?.to_owned(),
                fields.text("result_json")?.to_owned(),
            );
            if self.rows.insert(key, receipt).is_some() {
                return Err(STORAGE);
            }
        }
        Ok(())
    }

    fn observe(&mut self, task: &str, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => self.rows.clear(),
            Change::Row {
                table: "runtime_requests",
                columns,
                row,
            } => self.insert(task, Fields(columns, row))?,
            Change::Delta {
                table: "runtime_requests",
                columns,
                touched,
                rows,
            } => {
                for key in *touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(STORAGE);
                    };
                    self.rows.remove(key);
                }
                for row in *rows {
                    self.insert(task, Fields(columns, row))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn worker_launch_status(current: bool) -> CoreResult<()> {
    if current {
        Ok(())
    } else {
        Err(CoreError::Refused("native_task_interrupted"))
    }
}

fn result_receipt(raw: Option<&str>, ambiguous: bool) -> CoreResult<Option<Value>> {
    if ambiguous {
        return Err(CoreError::Refused("native_result_receipt_ambiguous"));
    }
    raw.map(|raw| Ok(serde_json::from_str(raw)?)).transpose()
}

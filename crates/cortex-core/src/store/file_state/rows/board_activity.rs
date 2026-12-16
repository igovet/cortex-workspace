//! Native board facts about current coordinator and worker activity.
use super::{Cell, Change, Record, column};
use crate::{CoreError, CoreResult};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BoardActivity {
    pub confirmed: bool,
    pub waiter: &'static str,
}

struct Channel {
    role: String,
    attempt: String,
    assignment: Option<String>,
    epoch: i64,
    expires_at: Option<String>,
}

struct Provision {
    channel: String,
    assignment: String,
    attempt: String,
    role: String,
    epoch: i64,
    bound: bool,
}

struct Node {
    stage: String,
    revision: i64,
    role: String,
    assignment: Option<String>,
}

/// Retain only qualifying rows, indexed by task for card reads and physical
/// key for delta removals. A touched key may refer to a filtered-out row.
struct TaskRows<T> {
    tasks: HashMap<Arc<str>, HashMap<i64, T>>,
    keys: HashMap<i64, Arc<str>>,
}

impl<T> Default for TaskRows<T> {
    fn default() -> Self {
        Self {
            tasks: HashMap::new(),
            keys: HashMap::new(),
        }
    }
}

impl<T> TaskRows<T> {
    fn insert(&mut self, task: &str, key: i64, row: T) -> CoreResult<()> {
        let task = self
            .tasks
            .get_key_value(task)
            .map(|(task, _)| task.clone())
            .unwrap_or_else(|| Arc::from(task));
        if self.keys.insert(key, task.clone()).is_some() {
            return Err(INVALID);
        }
        self.tasks.entry(task).or_default().insert(key, row);
        Ok(())
    }

    fn remove(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            if let Some(task) = self.keys.remove(key) {
                let rows = self.tasks.get_mut(&task).ok_or(INVALID)?;
                rows.remove(key).ok_or(INVALID)?;
                if rows.is_empty() {
                    self.tasks.remove(&task);
                }
            }
        }
        Ok(())
    }

    fn values(&self, task: &str) -> impl Iterator<Item = &T> + Clone {
        self.tasks.get(task).into_iter().flat_map(HashMap::values)
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct BoardActivityRows {
    channels: TaskRows<(String, Channel)>,
    provisions: TaskRows<Provision>,
    nodes: TaskRows<Node>,
    stopped: TaskRows<()>,
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|index| self.1.get(index))
            .ok_or(INVALID)
    }

    fn optional_text(&self, name: &str) -> CoreResult<Option<&str>> {
        match self.get(name)? {
            Cell::Text(text) => Ok(Some(text)),
            Cell::Null => Ok(None),
            _ => Err(INVALID),
        }
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        self.optional_text(name)?.ok_or(INVALID)
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

impl BoardActivityRows {
    fn insert(
        &mut self,
        table: &str,
        fields: Fields<'_>,
        wanted: &HashSet<&str>,
    ) -> CoreResult<()> {
        if !matches!(
            table,
            "trusted_channels" | "delegation_provisioning" | "runtime_nodes" | "task_stopped"
        ) {
            return Ok(());
        }
        let task = fields.text("task_id")?;
        if !wanted.contains(task) {
            return Ok(());
        }
        match table {
            "trusted_channels" => {
                let role = fields.text("role")?;
                if !matches!(role, "worker" | "coordinator" | "outcome-provider")
                    || fields.optional_text("revoked_at")?.is_some()
                {
                    return Ok(());
                }
                let Some(attempt) = fields.optional_text("attempt_id")? else {
                    return Ok(());
                };
                self.channels.insert(
                    task,
                    fields.integer("rowid")?,
                    (
                        fields.text("channel_id")?.to_owned(),
                        Channel {
                            role: role.to_owned(),
                            attempt: attempt.to_owned(),
                            assignment: fields.optional_text("assignment_id")?.map(str::to_owned),
                            epoch: fields.integer("owner_epoch")?,
                            expires_at: fields.optional_text("expires_at")?.map(str::to_owned),
                        },
                    ),
                )
            }
            "delegation_provisioning" => {
                if fields.text("step")? != "ready" || fields.text("status")? != "ready" {
                    return Ok(());
                }
                let (Some(channel), Some(attempt)) = (
                    fields.optional_text("channel_id")?,
                    fields.optional_text("attempt_id")?,
                ) else {
                    return Ok(());
                };
                self.provisions.insert(
                    task,
                    fields.integer("rowid")?,
                    Provision {
                        channel: channel.to_owned(),
                        assignment: fields.text("idempotency_key")?.to_owned(),
                        attempt: attempt.to_owned(),
                        role: fields.text("role_id")?.to_owned(),
                        epoch: fields.integer("owner_epoch")?,
                        bound: fields
                            .optional_text("engine_session_ref")?
                            .is_some_and(|session| !session.is_empty()),
                    },
                )
            }
            "runtime_nodes" => {
                let stage = fields.text("stage")?;
                if fields.text("status")? != "running"
                    || !matches!(stage, "execution" | "review" | "outcome_review")
                    || fields.optional_text("result_json")?.is_some()
                {
                    return Ok(());
                }
                self.nodes.insert(
                    task,
                    fields.integer("rowid")?,
                    Node {
                        stage: stage.to_owned(),
                        revision: fields.integer("revision")?,
                        role: fields.text("role")?.to_owned(),
                        assignment: fields.optional_text("assignment_ref")?.map(str::to_owned),
                    },
                )
            }
            "task_stopped" => self.stopped.insert(task, fields.integer("rowid")?, ()),
            _ => Ok(()),
        }
    }

    pub(in crate::store::file_state) fn observe_selected(
        &mut self,
        change: &Change<'_>,
        wanted: &HashSet<&str>,
    ) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(table, Fields(columns, row), wanted)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                match *table {
                    "trusted_channels" => self.channels.remove(touched)?,
                    "delegation_provisioning" => self.provisions.remove(touched)?,
                    "runtime_nodes" => self.nodes.remove(touched)?,
                    "task_stopped" => self.stopped.remove(touched)?,
                    _ => return Ok(()),
                }
                for row in *rows {
                    self.insert(table, Fields(columns, row), wanted)?;
                }
            }
            Change::Activity(_) | Change::Sequences(_) => {}
        }
        Ok(())
    }

    pub(in crate::store::file_state) fn get(
        &self,
        task: &str,
        state: &str,
        revision: i64,
        epoch: i64,
        now: &str,
    ) -> BoardActivity {
        let stopped = self.stopped.tasks.contains_key(task);
        let mut current_nodes = self.nodes.values(task).filter(|node| {
            node.revision == revision
                && matches!(
                    (state, node.stage.as_str()),
                    ("EXECUTING", "execution" | "outcome_review") | ("REVIEWING", "review")
                )
        });
        let confirmed = !stopped
            && self.provisions.values(task).any(|provision| {
                provision.epoch == epoch
                    && self.channels.values(task).any(|(id, channel)| {
                        if id != &provision.channel
                            || channel.attempt != provision.attempt
                            || channel.epoch != epoch
                            || channel
                                .expires_at
                                .as_deref()
                                .is_some_and(|expiry| expiry <= now)
                        {
                            return false;
                        }
                        channel.role == "outcome-provider"
                            || (provision.bound
                                && (channel.role == "coordinator"
                                    || (channel.role == "worker"
                                        && channel.assignment.as_deref()
                                            == Some(provision.assignment.as_str())
                                        && current_nodes.clone().any(|node| {
                                            node.role == provision.role
                                                && node.assignment == channel.assignment
                                        }))))
                    })
            });
        let waiter = if !stopped && current_nodes.next().is_some() {
            "activity_waiting_for_worker_session"
        } else {
            "activity_waiting_for_coordinator_turn"
        };
        BoardActivity { confirmed, waiter }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_activity_checks_current_stage_attempt_epoch_and_expiry() -> CoreResult<()> {
        let task = "task";
        let now = "2026-01-02T00:00:00Z";
        let mut rows = BoardActivityRows::default();
        rows.nodes.insert(
            task,
            1,
            Node {
                stage: "outcome_review".into(),
                revision: 4,
                role: "worker-profile".into(),
                assignment: Some("assignment".into()),
            },
        )?;
        rows.provisions.insert(
            task,
            2,
            Provision {
                channel: "channel".into(),
                assignment: "assignment".into(),
                attempt: "attempt".into(),
                role: "worker-profile".into(),
                epoch: 3,
                bound: true,
            },
        )?;
        let channel = |attempt: &str, expires_at: &str| {
            (
                "channel".into(),
                Channel {
                    role: "worker".into(),
                    attempt: attempt.into(),
                    assignment: Some("assignment".into()),
                    epoch: 3,
                    expires_at: Some(expires_at.into()),
                },
            )
        };
        rows.channels
            .insert(task, 3, channel("old", "2026-01-03T00:00:00Z"))?;
        let expected = BoardActivity {
            confirmed: false,
            waiter: "activity_waiting_for_worker_session",
        };
        assert_eq!(rows.get(task, "EXECUTING", 4, 3, now), expected);
        rows.channels.remove(&[vec![Cell::Integer(3)]])?;
        rows.channels.insert(task, 3, channel("attempt", now))?;
        assert_eq!(rows.get(task, "EXECUTING", 4, 3, now), expected);
        rows.channels.remove(&[vec![Cell::Integer(3)]])?;
        rows.channels
            .insert(task, 3, channel("attempt", "2026-01-03T00:00:00Z"))?;
        assert!(rows.get(task, "EXECUTING", 4, 3, now).confirmed);
        assert_eq!(rows.get(task, "EXECUTING", 4, 2, now), expected);
        let coordinator_wait = BoardActivity {
            confirmed: false,
            waiter: "activity_waiting_for_coordinator_turn",
        };
        assert_eq!(rows.get(task, "REVIEWING", 4, 3, now), coordinator_wait);
        assert_eq!(rows.get(task, "EXECUTING", 5, 3, now), coordinator_wait);
        rows.stopped.insert(task, 4, ())?;
        assert_eq!(rows.get(task, "EXECUTING", 4, 3, now), coordinator_wait);
        Ok(())
    }
}

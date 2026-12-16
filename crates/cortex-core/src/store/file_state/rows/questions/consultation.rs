//! Poll the exact proposal from one committed file-state position.

use super::{column, log, scan_changes, Binding, Cell, Change, INVALID};
use crate::{
    lifecycle::waits::question_consultation::{REQUESTED, SETTLED},
    CoreError, CoreResult,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const STARTED: &str = "OWNER_DECISION_COORDINATOR_STARTED";
const DISPATCHED: &str = "WORKER_QUESTION_CONSULTATION_DISPATCHED";
const WAITING: &str = "NATIVE_RESOURCE_WAITING";
const ENDED: &str = "NATIVE_RESOURCE_WAIT_ENDED";
const MAX_ROWS: usize = 1024;
const MAX_PAYLOAD_BYTES: usize = 128 * 1024;

pub enum ConsultationWait {
    Settled(Value),
    Open {
        delivered: bool,
        waiting_for_memory: bool,
    },
    Stale,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Table {
    Event,
    Task,
    Node,
    Owner,
    Channel,
    Provision,
    Stopped,
}

impl Table {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "runtime_events" => Self::Event,
            "runtime_tasks" => Self::Task,
            "runtime_nodes" => Self::Node,
            "task_owners" => Self::Owner,
            "trusted_channels" => Self::Channel,
            "delegation_provisioning" => Self::Provision,
            "task_stopped" => Self::Stopped,
            _ => return None,
        })
    }

    fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Event => &["type", "payload_json"],
            Self::Task => &["state", "revision"],
            Self::Node => &[
                "revision",
                "assignment_ref",
                "role",
                "status",
                "result_json",
            ],
            Self::Owner => &["epoch"],
            Self::Channel => &[
                "channel_id",
                "role",
                "assignment_id",
                "owner_epoch",
                "attempt_id",
                "expires_at",
                "revoked_at",
            ],
            Self::Provision => &[
                "channel_id",
                "attempt_id",
                "engine_session_ref",
                "idempotency_key",
                "owner_epoch",
                "role_id",
                "step",
                "status",
            ],
            Self::Stopped => &[],
        }
    }
}

#[derive(Default)]
pub(super) struct ConsultationReader {
    key: Option<(PathBuf, String, String, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    rows: Facts,
}

#[derive(Default)]
struct Facts {
    rows: BTreeMap<(Table, i64), Vec<Cell>>,
    events: BTreeMap<i64, (&'static str, Value)>,
    unsupported: bool,
}

impl ConsultationReader {
    pub(super) fn cursor(&self) -> &log::Cursor {
        &self.cursor
    }

    pub(super) fn read(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
        proposal: &str,
    ) -> CoreResult<Option<ConsultationWait>> {
        if !self.key.as_ref().is_some_and(|(r, g, c, t, p)| {
            r == root && g == generation && c == checkout && t == task && p == proposal
        }) {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                generation.into(),
                checkout.into(),
                task.into(),
                proposal.into(),
            ));
        }
        let scanned = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| self.rows.observe(change, task, proposal),
        )
        .and_then(|next| {
            if next.is_some() {
                self.binding.validate(checkout)?;
            }
            Ok(next)
        });
        match scanned {
            Ok(Some(next)) => self.cursor.advance(next),
            Ok(None) if self.cursor.position().0 != 0 => {}
            Ok(None) => return Err(CoreError::Refused("file_state_log_corrupt")),
            Err(error) => {
                *self = Self::default();
                return Err(error);
            }
        }
        Ok(self.rows.status(proposal, &crate::now()))
    }
}

impl Facts {
    fn observe(&mut self, change: Change<'_>, task: &str, proposal: &str) -> CoreResult<()> {
        if matches!(change, Change::Reset) {
            *self = Self::default();
        }
        if self.unsupported {
            return Ok(());
        }
        match change {
            Change::Row {
                table,
                columns,
                row,
            } => {
                if let Some(table) = Table::named(table) {
                    self.insert(table, columns, row, task, proposal)?;
                }
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                if let Some(table) = Table::named(table) {
                    for key in touched {
                        let [Cell::Integer(key)] = key.as_slice() else {
                            return Err(INVALID);
                        };
                        if table == Table::Event {
                            self.events.remove(key);
                        } else {
                            self.rows.remove(&(table, *key));
                        }
                    }
                    for row in rows {
                        self.insert(table, columns, row, task, proposal)?;
                        if self.unsupported {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn insert(
        &mut self,
        table: Table,
        columns: &[String],
        row: &[Cell],
        task: &str,
        proposal: &str,
    ) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        if !text(field("task_id")?).is_some_and(|value| value == task) {
            return Ok(());
        }
        let Cell::Integer(id) = field(if table == Table::Event { "id" } else { "rowid" })? else {
            return Err(INVALID);
        };
        if table == Table::Event {
            let kind = match text(field("type")?) {
                Some(REQUESTED) => REQUESTED,
                Some(SETTLED) => SETTLED,
                Some(STARTED) => STARTED,
                Some(DISPATCHED) => DISPATCHED,
                Some(WAITING) => WAITING,
                Some(ENDED) => ENDED,
                _ => return Ok(()),
            };
            let raw = text(field("payload_json")?).ok_or(INVALID)?;
            if raw.len() > MAX_PAYLOAD_BYTES {
                self.mark_unsupported();
                return Ok(());
            }
            let Ok(payload) = serde_json::from_str::<Value>(raw) else {
                self.mark_unsupported();
                return Ok(());
            };
            // Runtime events use the canonical serde representation. Preserve
            // SQLite's handling of legacy JSON with ambiguous keys or types.
            if serde_json::to_string(&payload)? != raw {
                self.mark_unsupported();
                return Ok(());
            }
            let belongs = match kind {
                STARTED => payload["obstacle"] == proposal,
                WAITING => payload["consultation_proposal"] == proposal,
                ENDED => true,
                _ => payload["proposal"] == proposal,
            };
            if !belongs {
                return Ok(());
            }
            if self.events.insert(*id, (kind, payload)).is_some() {
                return Err(INVALID);
            }
        } else {
            let values = table
                .columns()
                .iter()
                .map(|name| {
                    let value = field(name)?;
                    // The predicate needs only NULL versus non-NULL for worker output.
                    Ok(if *name == "result_json" && !matches!(value, Cell::Null) {
                        Cell::Integer(1)
                    } else {
                        value.clone()
                    })
                })
                .collect::<CoreResult<Vec<_>>>()?;
            if self.rows.insert((table, *id), values).is_some() {
                return Err(INVALID);
            }
        }
        if self.rows.len() + self.events.len() > MAX_ROWS {
            self.mark_unsupported();
        }
        Ok(())
    }

    fn mark_unsupported(&mut self) {
        *self = Self {
            unsupported: true,
            ..Self::default()
        };
    }

    fn records(&self, table: Table) -> impl Iterator<Item = &[Cell]> {
        self.rows
            .range((table, i64::MIN)..=(table, i64::MAX))
            .map(|(_, row)| row.as_slice())
    }

    fn events(&self, kind: &'static str) -> impl Iterator<Item = (i64, &Value)> {
        self.events
            .iter()
            .filter_map(move |(&id, (found, payload))| (*found == kind).then_some((id, payload)))
    }

    fn status(&self, proposal: &str, now: &str) -> Option<ConsultationWait> {
        if self.unsupported {
            return None;
        }
        if let Some((_, payload)) = self.events(SETTLED).next() {
            return Some(ConsultationWait::Settled(payload.clone()));
        }
        let Some([Cell::Text(state), Cell::Integer(revision)]) = self.records(Table::Task).next()
        else {
            return Some(ConsultationWait::Stale);
        };
        if !matches!(state.as_str(), "EXECUTING" | "REVIEWING")
            || self.records(Table::Stopped).next().is_some()
        {
            return Some(ConsultationWait::Stale);
        }
        let mut current = false;
        for (_, request) in self.events(REQUESTED) {
            let request_revision = request["revision"].as_i64()?;
            if request_revision != *revision {
                continue;
            }
            current |= self.authorized(request, *revision, now)?;
        }
        if !current {
            return Some(ConsultationWait::Stale);
        }
        let mut delivered = false;
        for (start_id, start) in self.events(STARTED) {
            let channel = start["channel_id"].as_str()?;
            for (id, dispatch) in self.events(DISPATCHED) {
                if id > start_id && dispatch["channel_id"].as_str()? == channel {
                    delivered = true;
                    break;
                }
            }
        }
        let mut waiting_for_memory = false;
        for (id, wait) in self.events(WAITING) {
            if wait["consultation_proposal"] != proposal
                || !wait["reason"].as_str()?.starts_with("memory_")
            {
                continue;
            }
            let wait_key = match &wait["wait_id"] {
                Value::Null => {
                    waiting_for_memory = true;
                    break;
                }
                Value::String(key) => key,
                _ => return None,
            };
            let mut closed = false;
            for (end, ended) in self.events(ENDED) {
                if end > id {
                    match &ended["wait_id"] {
                        Value::String(key) => closed |= key == wait_key,
                        Value::Null => {}
                        _ => return None,
                    }
                }
            }
            waiting_for_memory |= !closed;
        }
        Some(ConsultationWait::Open {
            delivered,
            waiting_for_memory,
        })
    }

    fn authorized(&self, request: &Value, revision: i64, now: &str) -> Option<bool> {
        let (assignment, channel, attempt, session, epoch) = (
            request["assignment_ref"].as_str()?,
            request["worker_channel"].as_str()?,
            request["attempt_id"].as_str()?,
            request["session_id"].as_str()?,
            request["owner_epoch"].as_i64()?,
        );
        let role = self.records(Table::Node).find_map(|row| match row {
            [Cell::Integer(r), Cell::Text(bound), Cell::Text(role), Cell::Text(status), Cell::Null]
                if *r == revision && bound == assignment && status == "running" =>
            {
                Some(role)
            }
            _ => None,
        });
        let Some(role) = role else {
            return Some(false);
        };
        let owner = self
            .records(Table::Owner)
            .any(|row| matches!(row, [Cell::Integer(bound)] if *bound == epoch));
        let channel_current = self.records(Table::Channel).any(|row| match row {
            [Cell::Text(id), Cell::Text(role), Cell::Text(bound), Cell::Integer(owner), Cell::Text(channel_attempt), expiry, Cell::Null] => {
                id == channel && role == "worker" && bound == assignment && *owner == epoch
                    && channel_attempt == attempt
                    && (matches!(expiry, Cell::Null) || text(expiry).is_some_and(|value| value > now))
            }
            _ => false,
        });
        let provision = self.records(Table::Provision).any(|row| match row {
            [Cell::Text(id), Cell::Text(bound_attempt), Cell::Text(bound_session), Cell::Text(bound_assignment), Cell::Integer(owner), Cell::Text(profile), Cell::Text(step), Cell::Text(status)] => {
                id == channel && bound_attempt == attempt && bound_session == session
                    && bound_assignment == assignment && *owner == epoch && profile == role
                    && step == "ready" && status == "ready"
            }
            _ => false,
        });
        Some(owner && channel_current && provision)
    }
}

fn text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text(value) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn consultation_requires_current_authority_and_exact_delivered_channel() {
        let t = |s: &str| Cell::Text(s.to_owned());
        let i = Cell::Integer;
        let mut facts = Facts::default();
        for (table, row) in [
            (Table::Task, vec![t("EXECUTING"), i(2)]),
            (Table::Owner, vec![i(1)]),
            (
                Table::Node,
                vec![
                    i(2),
                    t("assignment"),
                    t("profile"),
                    t("running"),
                    Cell::Null,
                ],
            ),
            (
                Table::Channel,
                vec![
                    t("worker"),
                    t("worker"),
                    t("assignment"),
                    i(1),
                    t("attempt"),
                    Cell::Null,
                    Cell::Null,
                ],
            ),
            (
                Table::Provision,
                vec![
                    t("worker"),
                    t("attempt"),
                    t("session"),
                    t("assignment"),
                    i(1),
                    t("profile"),
                    t("ready"),
                    t("ready"),
                ],
            ),
        ] {
            facts.rows.insert((table, 1), row);
        }
        facts.events.extend([
            (1, (REQUESTED, json!({"revision":2,"assignment_ref":"assignment","worker_channel":"worker","attempt_id":"attempt","session_id":"session","owner_epoch":1}))),
            (2, (STARTED, json!({"channel_id":"coordinator"}))),
            (3, (DISPATCHED, json!({"channel_id":"wrong"}))),
            (4, (WAITING, json!({"consultation_proposal":"proposal","reason":"memory_headroom","wait_id":"memory"}))),
        ]);
        assert!(matches!(
            facts.status("proposal", "now"),
            Some(ConsultationWait::Open {
                delivered: false,
                waiting_for_memory: true
            })
        ));
        facts.events.extend([
            (5, (DISPATCHED, json!({"channel_id":"coordinator"}))),
            (6, (ENDED, json!({"wait_id":"memory"}))),
        ]);
        assert!(matches!(
            facts.status("proposal", "now"),
            Some(ConsultationWait::Open {
                delivered: true,
                waiting_for_memory: false
            })
        ));
        facts.rows.remove(&(Table::Owner, 1));
        assert!(matches!(
            facts.status("proposal", "now"),
            Some(ConsultationWait::Stale)
        ));
        let outcome = json!({"proposal":"proposal","disposition":"unresolved"});
        facts.events.insert(7, (SETTLED, outcome.clone()));
        assert!(
            matches!(facts.status("proposal", "now"), Some(ConsultationWait::Settled(value)) if value == outcome)
        );
    }
}

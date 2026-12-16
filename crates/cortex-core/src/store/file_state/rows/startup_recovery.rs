//! Candidate discovery for startup recovery without opening the SQL projection.
use super::{column, scan_generation, Cell, Change};
use crate::store::file_state::generation;
use crate::{CoreError, CoreResult, Store};
use std::collections::{BTreeMap, BTreeSet};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(serde::Deserialize)]
struct ExecutionHost {
    execution_host: String,
}

fn native_creation(json: &str) -> bool {
    // Missing or ambiguous evidence can only schedule an extra recovery pass.
    serde_json::from_str::<ExecutionHost>(json).is_ok_and(|event| event.execution_host == "rust")
}

#[derive(Default)]
struct Candidates {
    process_or_start: BTreeMap<&'static str, BTreeSet<i64>>,
    runtime: BTreeMap<i64, (String, bool)>,
    native_events: BTreeMap<i64, String>,
}

impl Candidates {
    fn observe(&mut self, relation: Relation, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let text = |name| match field(name)? {
            Cell::Text(value) => Ok(value.as_str()),
            _ => Err(INVALID),
        };
        let key = integer(field(relation.key())?)?;
        match relation {
            Relation::Runtime => {
                let terminal = matches!(text("state")?, "COMPLETED" | "CANCELLED" | "FAILED");
                if self
                    .runtime
                    .insert(key, (text("task_id")?.into(), terminal))
                    .is_some()
                {
                    return Err(INVALID);
                }
            }
            Relation::Events => {
                if matches!(text("type")?, "TASK_CREATED" | "NATIVE_TASK_ADOPTED") {
                    let json = text("payload_json")?;
                    if native_creation(json)
                        && self
                            .native_events
                            .insert(key, text("task_id")?.into())
                            .is_some()
                    {
                        return Err(INVALID);
                    }
                }
            }
            Relation::ProcessOrStart {
                table,
                column,
                condition,
            } => {
                let matches = |expected| Ok::<_, CoreError>(text(column)? == expected);
                let pending = match condition {
                    Pending::Equals(value) => matches(value)?,
                    Pending::Other(value) => !matches(value)?,
                    Pending::Null => matches!(field(column)?, Cell::Null),
                };
                if pending && !self.process_or_start.entry(table).or_default().insert(key) {
                    return Err(INVALID);
                }
            }
        }
        Ok(())
    }

    fn remove(&mut self, relation: Relation, key: i64) {
        match relation {
            Relation::Runtime => {
                self.runtime.remove(&key);
            }
            Relation::Events => {
                self.native_events.remove(&key);
            }
            Relation::ProcessOrStart { table, .. } => {
                if let Some(keys) = self.process_or_start.get_mut(table) {
                    keys.remove(&key);
                }
            }
        }
    }

    fn pending(&self) -> (bool, bool) {
        let unfinished = self.runtime.values().any(|(_, terminal)| !terminal);
        let native: BTreeSet<_> = self.native_events.values().collect();
        let legacy_finished = self
            .runtime
            .values()
            .any(|(task, terminal)| *terminal && !native.contains(task));
        (
            legacy_finished || self.process_or_start.values().any(|keys| !keys.is_empty()),
            unfinished,
        )
    }
}

#[derive(Clone, Copy)]
enum Pending {
    Equals(&'static str),
    Other(&'static str),
    Null,
}

#[derive(Clone, Copy)]
enum Relation {
    Runtime,
    Events,
    ProcessOrStart {
        table: &'static str,
        column: &'static str,
        condition: Pending,
    },
}

impl Relation {
    fn named(table: &str) -> Option<Self> {
        Some(match table {
            "runtime_tasks" => Self::Runtime,
            "runtime_events" => Self::Events,
            "workspace_starts" => Self::ProcessOrStart {
                table: "workspace_starts",
                column: "state",
                condition: Pending::Equals("unknown"),
            },
            "attempt_process_registry" => Self::ProcessOrStart {
                table: "attempt_process_registry",
                column: "terminated_at",
                condition: Pending::Null,
            },
            "delegation_provisioning" => Self::ProcessOrStart {
                table: "delegation_provisioning",
                column: "status",
                condition: Pending::Other("terminated"),
            },
            "capacity_reservations" => Self::ProcessOrStart {
                table: "capacity_reservations",
                column: "state",
                condition: Pending::Other("released"),
            },
            _ => return None,
        })
    }

    fn key(self) -> &'static str {
        match self {
            Self::Events => "id",
            _ => "rowid",
        }
    }
}

fn integer(cell: &Cell) -> CoreResult<i64> {
    match cell {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

impl Store {
    /// Called by the exclusive runtime before accepting requests. Preserve
    /// atomic withdrawal for a mixed batch of infrastructure and access cards.
    pub fn reconcile_startup_questions(&self) -> CoreResult<()> {
        if let Some(state) = &self.file_state {
            let open = {
                let _access = self.access()?;
                let root = self.key.root().to_str().ok_or(INVALID)?;
                let id = {
                    let replica = state.replica.lock().map_err(|_| INVALID)?;
                    generation(&replica.selector)?
                };
                let mut open = BTreeMap::new();
                let insert = |open: &mut BTreeMap<i64, (String, String, bool)>,
                              columns: &[String],
                              row: &[Cell]|
                 -> CoreResult<()> {
                    let field = |name| {
                        column(columns, name)
                            .and_then(|i| row.get(i))
                            .ok_or(INVALID)
                    };
                    let text = |name| match field(name)? {
                        Cell::Text(value) => Ok(value.as_str()),
                        _ => Err(INVALID),
                    };
                    if text("status")? == "open" {
                        let key = integer(field("rowid")?)?;
                        let permission = text("dedup_key")?
                            .starts_with(crate::permission_decisions::DEDUP_PREFIX);
                        if open
                            .insert(
                                key,
                                (text("task_id")?.into(), text("id")?.into(), permission),
                            )
                            .is_some()
                        {
                            return Err(INVALID);
                        }
                    }
                    Ok(())
                };
                scan_generation(&self.key.directory(), &id, root, |change| {
                    match change {
                        Change::Reset => open.clear(),
                        Change::Row {
                            table: "pending_questions",
                            columns,
                            row,
                        } => insert(&mut open, columns, row)?,
                        Change::Delta {
                            table: "pending_questions",
                            columns,
                            touched,
                            rows,
                        } => {
                            for key in touched {
                                let [key] = key.as_slice() else {
                                    return Err(INVALID);
                                };
                                open.remove(&integer(key)?);
                            }
                            for row in rows {
                                insert(&mut open, columns, row)?;
                            }
                        }
                        _ => {}
                    }
                    Ok(())
                })?;
                open
            };
            if open.is_empty() {
                return Ok(());
            }
            if open.len() == 1 {
                if let Some((task, question, true)) = open.values().next() {
                    if self
                        .file_withdraw_permission(task, question, Some("service_restarted"))?
                        .is_some()
                    {
                        return Ok(());
                    }
                }
            }
        }
        self.write(|db| {
            crate::permission_decisions::withdraw_all_open_tx(db, "service_restarted")?;
            crate::lifecycle::stale_questions::withdraw_stale_all_tx(db)?;
            Ok(())
        })
    }

    /// Whether startup may have process/legacy-start work and unfinished task
    /// work. A positive flag only schedules the ordinary fenced recovery logic.
    pub fn startup_recovery_candidates(&self) -> CoreResult<(bool, bool)> {
        let Some(state) = &self.file_state else {
            return Ok((true, true));
        };
        let _access = self.access()?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let id = generation(&replica.selector)?;
        drop(replica);
        let mut candidates = Candidates::default();
        scan_generation(&self.key.directory(), &id, root, |change| {
            match change {
                Change::Reset => candidates = Candidates::default(),
                Change::Row {
                    table,
                    columns,
                    row,
                } => {
                    if let Some(relation) = Relation::named(table) {
                        candidates.observe(relation, columns, row)?;
                    }
                }
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    if let Some(relation) = Relation::named(table) {
                        for key in touched {
                            let [key] = key.as_slice() else {
                                return Err(INVALID);
                            };
                            candidates.remove(relation, integer(key)?);
                        }
                        for row in rows {
                            candidates.observe(relation, columns, row)?;
                        }
                    }
                }
                Change::Activity(_) | Change::Sequences(_) => {}
            }
            Ok(())
        })?;
        Ok(candidates.pending())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_creation_requires_one_unambiguous_host() {
        assert!(native_creation(r#"{"task":"t","execution_host":"rust"}"#));
        for invalid in [
            r#"{}"#,
            r#"{"execution_host":null}"#,
            r#"{"execution_host":"legacy","execution_host":"rust"}"#,
            "bad",
        ] {
            assert!(!native_creation(invalid));
        }
    }

}

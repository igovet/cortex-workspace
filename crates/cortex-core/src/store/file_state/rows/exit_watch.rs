//! Necessary row conditions for periodic exit and late command recovery.
use super::{binding::Binding, column, scan_changes, Cell, Change};
use crate::store::file_state::{generation, log};
use crate::{CoreError, CoreResult, Store};
use std::collections::BTreeSet;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const MAX_CANDIDATE_ROWS: usize = 4096;

#[derive(Default)]
pub(in crate::store::file_state) struct ExitWatch {
    generation: String,
    cursor: log::Cursor,
    binding: Binding,
    // At most one key per candidate row. An oversized generation uses SQL
    // until the next snapshot, which can restore the bounded index.
    candidates: Option<Candidates>,
}

#[derive(Default)]
struct Candidates {
    exits: BTreeSet<(Relation, i64)>,
    late: BTreeSet<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Relation {
    Provisioning,
    Reservation,
    Runtime,
}

impl Relation {
    fn named(table: &str) -> Option<Self> {
        match table {
            "delegation_provisioning" => Some(Self::Provisioning),
            "capacity_reservations" => Some(Self::Reservation),
            "runtime_tasks" => Some(Self::Runtime),
            _ => None,
        }
    }

    fn observe(
        self,
        columns: &[String],
        row: &[Cell],
        candidates: &mut Candidates,
    ) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let is = |name, expected: &str| {
            Ok::<_, CoreError>(matches!(field(name)?, Cell::Text(value) if value == expected))
        };

        // These are necessary conditions from the respective SQL UNION arms
        // and late question query. Joins and the remaining predicates stay in SQL.
        match self {
            Self::Provisioning
                if is("status", "ambiguous")? && !matches!(field("attempt_id")?, Cell::Null) =>
            {
                candidates.exits.insert((self, key(field("rowid")?)?));
            }
            Self::Reservation if is("state", "ambiguous")? => {
                candidates.exits.insert((self, key(field("rowid")?)?));
            }
            Self::Runtime if is("state", "RECOVERING")? => {
                if is("blocker", "automatic_continuation_pending")? {
                    candidates.exits.insert((self, key(field("rowid")?)?));
                } else if is("blocker", "native_outside_outcome_unknown")? {
                    candidates.late.insert(key(field("rowid")?)?);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn key(cell: &Cell) -> CoreResult<i64> {
    match cell {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

impl ExitWatch {
    fn observe(&mut self, change: Change<'_>) -> CoreResult<()> {
        if matches!(&change, Change::Reset) {
            self.candidates = Some(Candidates::default());
            return Ok(());
        }
        let Some(candidates) = &mut self.candidates else {
            return Ok(());
        };
        match change {
            Change::Row {
                table,
                columns,
                row,
            } => {
                if let Some(relation) = Relation::named(table) {
                    relation.observe(columns, row, candidates)?;
                }
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                if let Some(relation) = Relation::named(table) {
                    for touched in touched {
                        let [id] = touched.as_slice() else {
                            return Err(INVALID);
                        };
                        let id = key(id)?;
                        candidates.exits.remove(&(relation, id));
                        if relation == Relation::Runtime {
                            candidates.late.remove(&id);
                        }
                    }
                    for row in rows {
                        relation.observe(columns, row, candidates)?;
                        if candidates.exits.len() + candidates.late.len() > MAX_CANDIDATE_ROWS {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        if candidates.exits.len() + candidates.late.len() > MAX_CANDIDATE_ROWS {
            self.candidates = None;
        }
        Ok(())
    }
}

impl Store {
    /// Returns whether the committed head may contain an unconfirmed exit or
    /// a late question command, respectively. A positive flag requires SQL.
    pub fn exit_recovery_candidates(&self) -> CoreResult<(bool, bool)> {
        let Some(state) = &self.file_state else {
            return Ok((true, true));
        };
        let _access = self.access()?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let replica = state.replica.lock().map_err(|_| INVALID)?;
        let id = generation(&replica.selector)?;
        let watch = replica
            .shared
            .lock()
            .map_err(|_| INVALID)?
            .as_ref()
            .ok_or(INVALID)?
            .exit_watch
            .clone();
        drop(replica);
        let mut cache = watch.lock().map_err(|_| INVALID)?;
        let mut next = std::mem::take(&mut *cache);
        if next.generation != id {
            next = ExitWatch {
                generation: id.clone(),
                ..Default::default()
            };
        }
        // Keep the visitor separate from its binding and commit both only after
        // validation. An interrupted or invalid scan discards the staged state.
        let mut binding = std::mem::take(&mut next.binding);
        let mut cursor = std::mem::take(&mut next.cursor);
        if let Some(committed) = scan_changes(
            &self.key.directory(),
            &id,
            &cursor,
            &mut binding,
            |change| next.observe(change),
        )? {
            binding.validate(root)?;
            cursor.advance(committed);
        }
        next.cursor = cursor;
        next.binding = binding;
        let result = next.candidates.as_ref().map_or((true, true), |candidates| {
            (!candidates.exits.is_empty(), !candidates.late.is_empty())
        });
        *cache = next;
        Ok(result)
    }
}

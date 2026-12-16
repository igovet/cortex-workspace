//! Visit a pinned committed generation with the typed row decoders.

use super::{binding::Binding, direct, direct_delta, Cell, Record, Sequences, SNAPSHOT_START};
use crate::store::file_state::{activity, log};
use crate::{CoreError, CoreResult};
use std::{io::Read, path::Path};

pub(in crate::store::file_state) enum Change<'a> {
    Reset,
    Row {
        table: &'a str,
        columns: &'a [String],
        row: &'a [Cell],
    },
    Delta {
        table: &'a str,
        columns: &'a [String],
        touched: &'a [Record],
        rows: &'a [Record],
    },
    Sequences(&'a Sequences),
    Activity(&'a activity::Activity),
}

fn snapshot(
    reader: impl Read,
    binding: &mut Binding,
    visit: &mut impl FnMut(Change<'_>) -> CoreResult<()>,
) -> CoreResult<()> {
    *binding = Binding::default();
    visit(Change::Reset)?;
    let sequences = direct::scan_snapshot(reader, |table, columns, row| {
        binding.insert(table, columns, &row)?;
        visit(Change::Row {
            table,
            columns,
            row: &row,
        })
    })?;
    visit(Change::Sequences(&sequences))
}

/// Read from the start and verify the resulting project binding.
pub(in crate::store::file_state) fn scan_generation(
    root: &Path,
    generation: &str,
    project_root: &str,
    visit: impl FnMut(Change<'_>) -> CoreResult<()>,
) -> CoreResult<(Binding, log::Cursor)> {
    let mut binding = Binding::default();
    let cursor = scan_changes(
        root,
        generation,
        &log::Cursor::default(),
        &mut binding,
        visit,
    )?
    .ok_or(CoreError::Refused("file_state_log_corrupt"))?;
    binding.validate(project_root)?;
    Ok((binding, cursor))
}

pub(in crate::store::file_state) fn scan_generation_through(
    root: &Path,
    generation: &str,
    project_root: &str,
    tip: &log::Cursor,
    visit: impl FnMut(Change<'_>) -> CoreResult<()>,
) -> CoreResult<()> {
    let mut binding = Binding::default();
    let empty = log::Cursor::default();
    let next = replay(
        log::Changes::through(root, generation, tip, &empty)?,
        &mut binding,
        visit,
    )?;
    if next.position() != tip.position() {
        return Err(CoreError::Refused("file_state_log_corrupt"));
    }
    binding.validate(project_root).map(|_| ())
}

/// Keep multiple visitors on the same committed prefix.
pub(in crate::store::file_state) struct GenerationScan<'a> {
    changes: log::Changes<'a>,
    project_root: &'a str,
    verified: Option<log::Cursor>,
}

impl<'a> GenerationScan<'a> {
    pub(in crate::store::file_state) fn new(
        root: &Path,
        generation: &'a str,
        project_root: &'a str,
        cursor: &'a log::Cursor,
    ) -> CoreResult<Self> {
        let changes = log::changes(root, generation, cursor)?
            .ok_or(CoreError::Refused("file_state_log_corrupt"))?;
        Ok(Self {
            changes,
            project_root,
            verified: None,
        })
    }

    pub(in crate::store::file_state) fn scan(
        &mut self,
        visit: impl FnMut(Change<'_>) -> CoreResult<()>,
    ) -> CoreResult<()> {
        let mut binding = Binding::default();
        let next = replay(self.changes.duplicate()?, &mut binding, visit)?;
        binding.validate(self.project_root)?;
        if self
            .verified
            .as_ref()
            .is_some_and(|verified| verified != &next)
        {
            return Err(CoreError::Refused("file_state_log_corrupt"));
        }
        self.verified = Some(next);
        Ok(())
    }
}

/// Read from a previously verified cursor. Commit the returned cursor and
/// staged visitor state only after validating the updated project binding.
/// On error both the staged binding and visitor state must be discarded.
pub(in crate::store::file_state) fn scan_changes(
    root: &Path,
    generation: &str,
    cursor: &log::Cursor,
    binding: &mut Binding,
    visit: impl FnMut(Change<'_>) -> CoreResult<()>,
) -> CoreResult<Option<log::Cursor>> {
    let Some(changes) = log::changes(root, generation, cursor)? else {
        return Ok(None);
    };
    replay(changes, binding, visit).map(Some)
}

fn replay(
    changes: log::Changes<'_>,
    binding: &mut Binding,
    mut visit: impl FnMut(Change<'_>) -> CoreResult<()>,
) -> CoreResult<log::Cursor> {
    changes.read(|payload| match payload {
        log::Payload::Snapshot(reader) => snapshot(reader, binding, &mut visit),
        log::Payload::Delta(bytes) if activity::is_record(bytes) => {
            visit(Change::Activity(&activity::direct::decode(bytes)?))
        }
        log::Payload::Delta(bytes) if bytes.starts_with(SNAPSHOT_START) => {
            snapshot(bytes, binding, &mut visit)
        }
        log::Payload::Delta(bytes) => {
            let sequences = direct_delta::scan_delta(bytes, |table, columns, touched, rows| {
                binding.apply_delta(table, columns, touched, rows)?;
                visit(Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                })
            })?;
            visit(Change::Sequences(&sequences))
        }
    })
}

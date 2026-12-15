//! Transient, file-backed indexes for the format-13 display journal.
//! SQL owns the current root locators, including rollback and WAL visibility.
//! Rebuild the index from the committed generation when opening a fresh replica.
pub(crate) mod index;
pub(crate) mod mutation;
mod vtab;

use crate::CoreResult;
pub(crate) use index::Index;
use rusqlite::Connection;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Table {
    Transcript,
    Updates,
}

pub(crate) fn install(db: &Connection, index: Arc<Index>, first: bool) -> CoreResult<()> {
    vtab::register(db, index.clone())?;
    mutation::install(db, index, first)
}

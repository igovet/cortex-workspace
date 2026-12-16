//! Negative coverage for the file-native snapshot verifier.
//!
//! These tests deliberately mutate the frozen source after its snapshot was
//! emitted. A verifier that only checks framing or a digest of the snapshot
//! itself would incorrectly accept each of these changes.

use super::Catalog;
use crate::{CoreError, CoreResult};

fn source() -> CoreResult<(rusqlite::Connection, Catalog, Vec<u8>)> {
    let db = super::super::memory()?;
    db.execute(
        "INSERT INTO tasks(id,project_root,created_at) VALUES ('task','/fixture','now')",
        [],
    )?;
    let catalog = Catalog::load(&db)?;
    let snapshot = catalog.snapshot(&db)?;
    Ok((db, catalog, snapshot))
}

#[test]
fn typed_cell_mutation_is_rejected() -> CoreResult<()> {
    let (db, catalog, snapshot) = source()?;
    db.execute(
        "UPDATE tasks SET project_root='/changed' WHERE id='task'",
        [],
    )?;
    assert!(matches!(
        catalog.verify_snapshot(&db, snapshot.as_slice()),
        Err(CoreError::Refused("file_state_verification_failed"))
    ));
    Ok(())
}

#[test]
fn deletion_is_rejected() -> CoreResult<()> {
    let (db, catalog, snapshot) = source()?;
    db.execute("DELETE FROM tasks WHERE id='task'", [])?;
    assert!(catalog.verify_snapshot(&db, snapshot.as_slice()).is_err());
    Ok(())
}

#[test]
fn sequence_change_is_rejected() -> CoreResult<()> {
    let (db, catalog, snapshot) = source()?;
    db.execute(
        "INSERT INTO sqlite_sequence(name,seq) VALUES ('tasks',99)",
        [],
    )?;
    assert!(catalog.verify_snapshot(&db, snapshot.as_slice()).is_err());
    Ok(())
}

#[test]
fn malformed_snapshot_tail_is_rejected() -> CoreResult<()> {
    let (db, catalog, mut snapshot) = source()?;
    snapshot.extend_from_slice(b" trailing");
    assert!(catalog.verify_snapshot(&db, snapshot.as_slice()).is_err());
    Ok(())
}

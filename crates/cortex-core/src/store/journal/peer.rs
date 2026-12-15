//! Private conversation bodies addressed by runtime peer message ID.

use super::{directory, files, Pointer};
use crate::{digest, CoreError, CoreResult};
use rusqlite::{types::Value, Connection};
use std::{io::Write, os::unix::fs::FileExt, path::Path};

const INVALID: CoreError = CoreError::Refused("invalid_peer_message_reference");

pub(crate) const MAX_BODY: usize = 16_000;
const MAX_RECORD: usize = 32_000;
const MAX_REFERENCE: usize = 128;

pub(in crate::store) fn stream_name(id: &str) -> String {
    format!("peer-{}", digest(id.as_bytes()))
}

pub(crate) fn store(db: &Connection, id: &str, body: &str) -> CoreResult<Value> {
    let Ok(path) = db.query_row("SELECT cortex_store_path()", [], |row| {
        row.get::<_, String>(0)
    }) else {
        return Ok(Value::Text(body.to_owned()));
    };
    write(Path::new(&path).parent().ok_or(INVALID)?, id, body)
}

fn write(root: &Path, id: &str, body: &str) -> CoreResult<Value> {
    let mut record = serde_json::to_vec(&(id, body))?;
    record.push(b'\n');
    if record.len() > MAX_RECORD {
        return Err(INVALID);
    }
    let (mut file, len) = files::locked_writer(root, &stream_name(id), true)?;
    if len > record.len() as u64 {
        return Err(INVALID);
    }
    let mut prefix = vec![0; len as usize];
    file.read_exact_at(&mut prefix, 0)?;
    if !record.starts_with(&prefix) {
        return Err(INVALID);
    }
    // A cutover retry can reuse a complete entry or finish an interrupted first
    // write. No retry changes a published byte or appends a duplicate record.
    file.write_all(&record[prefix.len()..])?;
    file.sync_data()?;
    let reference = Pointer(0, record.len(), digest(&record));
    Ok(Value::Blob(serde_json::to_vec(&reference)?))
}

pub(crate) fn resolve(db: &Connection, id: &str, value: Value) -> CoreResult<String> {
    let reference = match value {
        Value::Text(body) => return Ok(body),
        Value::Blob(reference) if reference.len() <= MAX_REFERENCE => reference,
        _ => return Err(INVALID),
    };
    let Pointer(offset, len, hash) = serde_json::from_slice(&reference).map_err(|_| INVALID)?;
    if offset != 0 || !(1..=MAX_RECORD).contains(&len) || hash.len() != 64 {
        return Err(INVALID);
    }
    let root = directory(db).ok_or(INVALID)?;
    let file = files::reader(&root, &stream_name(id))?;
    let bytes = files::read_range(&file, offset, len)?;
    if digest(&bytes) != hash {
        return Err(INVALID);
    }
    let (record_id, body): (String, String) =
        serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if record_id != id {
        return Err(INVALID);
    }
    Ok(body)
}

pub(in crate::store) fn prepare_cutover(db: &Connection, root: &Path) -> CoreResult<()> {
    let mut first = i64::MIN;
    loop {
        let rows = db
            .prepare(
                "SELECT id,message_id,body FROM peer_messages WHERE id>=? ORDER BY id LIMIT 128",
            )?
            .query_map([first], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Value>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if rows.is_empty() {
            return Ok(());
        }
        for (row, id, value) in rows {
            match value {
                Value::Text(body) => {
                    let reference = write(root, &id, &body)?;
                    db.execute(
                        "UPDATE peer_messages SET body=? WHERE id=?",
                        (reference, row),
                    )?;
                }
                reference => {
                    resolve(db, &id, reference)?;
                }
            }
            let Some(next) = row.checked_add(1) else {
                return Ok(());
            };
            first = next;
        }
    }
}

//! File-backed history rows (`host_transcript`, `host_updates`). Format 14
//! keeps one durable, append-only `history.index` beside the database; SQL
//! owns only the current root locators, including rollback and WAL
//! visibility. Every appended byte is synced before a root commits.
pub(crate) mod index;
pub(crate) mod mutation;
mod vtab;

use crate::{CoreError, CoreResult};
pub(crate) use index::Index;
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

pub(crate) const FILE: &str = "history.index";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Table {
    Transcript,
    Updates,
}

pub(crate) fn install(db: &Connection, index: Arc<Index>, first: bool) -> CoreResult<()> {
    vtab::register(db, index.clone())?;
    mutation::install(db, index, first)
}

type Registry = BTreeMap<(PathBuf, u64, u64, bool), Weak<Index>>;
static OPEN: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// One shared durable index per physical file in this process.
pub(crate) fn durable(directory: &Path, write: bool) -> CoreResult<Arc<Index>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = directory.join(FILE);
    let file = std::fs::File::options()
        .read(true)
        .write(write)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                CoreError::Refused("invalid_history_index")
            } else {
                e.into()
            }
        })?;
    let m = file.metadata()?;
    let key = (path, m.dev(), m.ino(), write);
    let mut map = OPEN
        .lock()
        .map_err(|_| CoreError::Refused("storage_unavailable"))?;
    map.retain(|_, v| v.strong_count() != 0);
    if let Some(index) = map.get(&key).and_then(Weak::upgrade) {
        return Ok(index);
    }
    let index = Arc::new(Index::open(file)?);
    map.insert(key, Arc::downgrade(&index));
    Ok(index)
}

/// Sync every durable index of this process with unsynced appends. Called
/// from the commit hook, before SQLite makes the new roots visible.
pub(crate) fn sync_all() -> CoreResult<()> {
    let open: Vec<Arc<Index>> = OPEN
        .lock()
        .map_err(|_| CoreError::Refused("storage_unavailable"))?
        .values()
        .filter_map(Weak::upgrade)
        .collect();
    for index in open {
        index.sync()?;
    }
    Ok(())
}

/// Attach the durable history of a format-14 store to a connection.
pub(crate) fn attach(
    db: &mut Connection,
    directory: &Path,
    write: bool,
) -> CoreResult<Arc<Index>> {
    let index = durable(directory, write)?;
    install(db, index.clone(), false)?;
    // The outbox installs its own commit hook later and also calls sync_all.
    db.commit_hook(Some(|| sync_all().is_err()))?;
    Ok(index)
}

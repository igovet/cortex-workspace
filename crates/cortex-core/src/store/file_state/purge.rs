//! A purge's durable selector decides which side of its prepared switch owns
//! the store. Only explicitly captured files are reclaimed.
use super::{generation, log, migrate::publish_new};
use crate::{
    error::refuse,
    store::{locks, migration},
    CoreError, CoreResult,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const PENDING: &str = ".format13-purge.pending";
const STAGE: &str = ".format13-purge.init";
const JOURNALS: &str = "history-jsonl";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Purge {
    old: String,
    next: String,
    journals: Vec<Journal>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    name: String,
    device: u64,
    inode: u64,
    ctime: i64,
    ctime_ns: i64,
}

fn exists(path: &Path) -> CoreResult<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(in crate::store) fn pending(root: &Path) -> CoreResult<bool> {
    Ok(exists(&root.join(PENDING))? || exists(&root.join(STAGE))?)
}

fn valid_generation(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_journal(name: &str) -> bool {
    name.strip_suffix(".jsonl")
        .is_some_and(crate::store::journal::valid_stream_name)
}

pub(super) fn prepare(root: &Path, old: &str, paths: &[PathBuf]) -> CoreResult<String> {
    let dir = root.join(JOURNALS);
    let mut journals = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_journal(name) && path.parent() == Some(&dir))
            .ok_or(CoreError::Refused("unsafe_storage"))?;
        locks::regular(path)?;
        let metadata = path.symlink_metadata()?;
        journals.push(Journal {
            name: name.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
        });
    }
    let next = uuid::Uuid::new_v4().simple().to_string();
    let base = root.join("file-state");
    for name in [
        next.clone(),
        format!(".{next}.init"),
        format!(".{next}.retired"),
    ] {
        if exists(&base.join(name))? {
            return refuse("file_state_generation_exists");
        }
    }
    let intent = Purge {
        old: old.to_owned(),
        next: next.clone(),
        journals,
    };
    let stage = root.join(STAGE);
    let mut file = migration::create(&stage)?;
    serde_json::to_writer(&mut file, &intent)?;
    file.flush()?;
    file.sync_all()?;
    publish_new(&stage, &root.join(PENDING))?;
    locks::sync_directory(root)?;
    Ok(next)
}

fn unlink_journals(root: &Path, journals: &[Journal]) -> CoreResult<()> {
    let dir = root.join(JOURNALS);
    if journals.is_empty() || !exists(&dir)? {
        return Ok(());
    }
    locks::private_directory(&dir, false)?;
    for journal in journals {
        let path = dir.join(&journal.name);
        let metadata = match path.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            other => other?,
        };
        if (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ) == (
            journal.device,
            journal.inode,
            journal.ctime,
            journal.ctime_ns,
        ) {
            locks::regular(&path)?;
            fs::remove_file(path)?;
        }
    }
    locks::sync_directory(&dir)
}

/// Run under the exclusive access fence. The selected generation and journal
/// identities decide what survived the switch, even when cleanup was partial.
pub(in crate::store) fn finish(db: &Connection, root: &Path, project: &Path) -> CoreResult<()> {
    reconcile(db, root, None, Some(project))
}

/// The replacement snapshot was fully verified under the same exclusive fences.
pub(super) fn finish_verified(db: &Connection, root: &Path, verified: &str) -> CoreResult<()> {
    reconcile(db, root, Some(verified), None)
}

fn reconcile(
    db: &Connection,
    root: &Path,
    verified: Option<&str>,
    project: Option<&Path>,
) -> CoreResult<()> {
    let path = root.join(PENDING);
    if !exists(&path)? {
        return remove_stage(root);
    }
    locks::regular(&path)?;
    let intent: Purge = serde_json::from_reader(locks::open_private(&path, false, true)?)?;
    if !valid_generation(&intent.old)
        || !valid_generation(&intent.next)
        || intent.old == intent.next
        || intent
            .journals
            .iter()
            .any(|entry| !valid_journal(&entry.name))
    {
        return refuse("unsafe_storage");
    }
    let selected = generation(db)?;
    if selected != intent.old && selected != intent.next {
        return refuse("file_state_changed");
    }
    if verified != Some(selected.as_str()) {
        // Validate the selected history and its checkout bindings before
        // deleting the only other generation or unlinking any journals.
        let project = project
            .and_then(Path::to_str)
            .ok_or(CoreError::Refused("invalid_project"))?;
        super::rows::validate_project_has_tasks(root, &selected, project).map_err(|error| {
            match error.code() {
                "project_storage_mismatch" => error,
                _ => CoreError::Refused("file_state_log_corrupt"),
            }
        })?;
    }
    remove_stage(root)?;
    if selected == intent.old {
        log::remove(root, &intent.next)?;
        log::clear_switch(root, &intent.old)?;
    } else {
        log::remove(root, &intent.old)?;
        unlink_journals(root, &intent.journals)?;
    }
    fs::remove_file(path)?;
    locks::sync_directory(root)
}

fn remove_stage(root: &Path) -> CoreResult<()> {
    let stage = root.join(STAGE);
    if exists(&stage)? {
        locks::regular(&stage)?;
        fs::remove_file(stage)?;
        locks::sync_directory(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const SNAP: &[u8] = br#"{"snapshot":true,"tables":[],"sequences":null}"#;
    const DELTA: &[u8] = br#"{"snapshot":false,"tables":[],"sequences":null}"#;
    use crate::store::journal::tests::Scratch;

    #[test]
    fn interrupted_purge_preserves_previous_generation_if_selected_history_is_damaged(
    ) -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let old = uuid::Uuid::new_v4().simple().to_string();
        log::create(root, &old, SNAP)?;
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE file_state_marker(singleton,generation)")?;
        db.execute("INSERT INTO file_state_marker VALUES (1,?)", [&old])?;
        let dir = root.join(JOURNALS);
        locks::private_directory(&dir, true)?;
        let journal = dir.join(format!("{}.jsonl", crate::digest(b"purged")));
        migration::create(&journal)?.write_all(b"old body")?;

        let next = prepare(root, &old, std::slice::from_ref(&journal))?;
        let mut cursor = log::create(root, &next, SNAP)?;
        log::append_routed(root, &next, &mut cursor, Some("retained"), DELTA)?;
        log::mark_switch(root, &old)?;
        db.execute("UPDATE file_state_marker SET generation=?", [&next])?;
        let base = root.join("file-state");
        let remaining = base.join(&next);
        let selected_log = remaining.join("transactions.jsonl");
        let saved = fs::read(&selected_log)?;
        let mut damaged = saved.clone();
        let payload = damaged.windows(2).position(|bytes| bytes == b"[]").unwrap();
        damaged[payload + 1] = b'}';
        fs::write(&selected_log, damaged)?;
        let old_log = base.join(&old).join("transactions.jsonl");
        let prior = fs::read(&old_log)?;
        let marker = fs::read(root.join(PENDING))?;
        assert_eq!(
            finish(&db, root, root).unwrap_err().code(),
            "file_state_log_corrupt"
        );
        assert_eq!(fs::read(&old_log)?, prior);
        assert_eq!(fs::read(&journal)?, b"old body");
        assert_eq!(fs::read(root.join(PENDING))?, marker);

        fs::write(selected_log, saved)?;
        let segment = remaining.join(format!("task-{}.jsonl", crate::digest(b"retained")));
        let moved = root.join("retained-segment");
        fs::rename(&segment, &moved)?;
        assert!(finish(&db, root, root).is_err());
        assert_eq!(fs::read(&old_log)?, prior);
        assert_eq!(fs::read(&journal)?, b"old body");
        assert_eq!(fs::read(root.join(PENDING))?, marker);

        fs::rename(moved, segment)?;
        finish(&db, root, root)?;
        assert!(!base.join(old).exists());
        assert!(!journal.exists());
        assert!(!pending(root)?);
        Ok(())
    }

    #[test]
    fn interrupted_purge_reclaims_only_the_generation_and_journals_authorized_by_selector(
    ) -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let old = uuid::Uuid::new_v4().simple().to_string();
        let unrelated = uuid::Uuid::new_v4().simple().to_string();
        log::create(root, &old, SNAP)?;
        log::create(root, &unrelated, SNAP)?;
        let base = root.join("file-state");
        let dir = root.join(JOURNALS);
        locks::private_directory(&dir, true)?;
        let paths: Vec<_> = (0..3)
            .map(|index| dir.join(format!("{}.jsonl", crate::digest(&[index]))))
            .collect();
        for path in &paths {
            migration::create(path)?.write_all(b"captured body")?;
        }
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE file_state_marker(singleton,generation)")?;
        db.execute("INSERT INTO file_state_marker VALUES (1,?)", [&old])?;

        let unpublished = prepare(root, &old, &paths)?;
        log::create(root, &unpublished, SNAP)?;
        log::mark_switch(root, &old)?;
        finish(&db, root, root)?;
        assert!(!base.join(unpublished).exists());
        assert!(!base.join(&old).join("switch").exists());
        assert!(paths.iter().all(|path| path.exists()));
        assert!(!pending(root)?);

        let next = prepare(root, &old, &paths)?;
        log::create(root, &next, SNAP)?;
        log::mark_switch(root, &old)?;
        db.execute("UPDATE file_state_marker SET generation=?", [&next])?;
        let retired = base.join(format!(".{old}.retired"));
        fs::rename(base.join(&old), &retired)?;
        // Simulate partial cleanup and a file now owned by a different inode.
        fs::remove_file(&paths[0])?;
        fs::rename(&paths[1], dir.join("former-body"))?;
        migration::create(&paths[1])?.write_all(b"unrelated body")?;
        finish(&db, root, root)?;
        finish(&db, root, root)?;
        assert!(!retired.exists());
        assert!(base.join(next).exists());
        assert!(base.join(unrelated).exists());
        assert_eq!(fs::read(&paths[1])?, b"unrelated body");
        assert!(!paths[2].exists());
        assert!(!pending(root)?);
        Ok(())
    }
}

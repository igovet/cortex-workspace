//! Append-only JSONL streams used for high-volume, non-authoritative history.
//!
//! Each stream has its own file, so unrelated agents do not contend on a common
//! append lock. Worker streams are grouped by their display session's digest.

use crate::{error::refuse, store::locks, CoreError, CoreResult};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const DIR: &str = "history-jsonl";

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(in crate::store) fn worker_stream_session_hash(name: &str) -> Option<&str> {
    let (session, attempt) = name.split_once('-')?;
    (hex_digest(session) && hex_digest(attempt)).then_some(session)
}

pub(in crate::store) fn valid_name(name: &str) -> bool {
    hex_digest(name)
        || worker_stream_session_hash(name).is_some()
        || name.strip_prefix("peer-").is_some_and(hex_digest)
}

fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn storage_error(error: io::Error) -> CoreError {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => CoreError::Refused("unsafe_jsonl_storage"),
        Some(libc::ENOENT) => CoreError::Refused("jsonl_body_missing"),
        _ => error.into(),
    }
}

fn open_directory(path: &Path) -> CoreResult<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(storage_error)
}

fn regular_file(file: &File, owner: u32) -> CoreResult<Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != owner
        || metadata.mode() & 0o077 != 0
    {
        return refuse("unsafe_jsonl_storage");
    }
    Ok(metadata)
}

fn open_stream(
    root: &Path,
    stream: &str,
    append: bool,
    create: bool,
) -> CoreResult<(File, File, File)> {
    if !valid_name(stream) {
        return refuse("invalid_jsonl_stream");
    }
    let root_handle = open_directory(root)?;
    locks::private_directory(root, false)?;
    let root_metadata = root_handle.metadata()?;
    let current = root.symlink_metadata()?;
    if (root_metadata.dev(), root_metadata.ino()) != (current.dev(), current.ino()) {
        return refuse("unsafe_jsonl_storage");
    }
    let owner = root_metadata.uid();

    // Resolve each journal entry relative to the already-open parent. A
    // replacement of either directory name cannot redirect the operation.
    let directory = descriptor_path(&root_handle).join(DIR);
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(storage_error(error)),
        }
    }
    let directory = open_directory(&directory)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return refuse("unsafe_jsonl_storage");
    }

    let path = descriptor_path(&directory).join(format!("{stream}.jsonl"));
    if create {
        match OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((root_handle, directory, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(storage_error(error)),
        }
    }
    // O_PATH identifies the inode without opening special files for I/O.
    let entry = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(&path)
        .map_err(storage_error)?;
    regular_file(&entry, owner)?;
    let file = OpenOptions::new()
        .read(true)
        .append(append)
        .open(descriptor_path(&entry))?;
    Ok((root_handle, directory, file))
}

/// Append one or more complete JSONL records and return the starting byte offset.
/// The caller must include a trailing newline in `line`.
pub(super) fn append(root: &Path, stream: &str, line: &[u8]) -> CoreResult<u64> {
    if !line.ends_with(b"\n") || line.contains(&0) {
        return refuse("invalid_jsonl_record");
    }
    let (mut file, offset) = reserve(root, stream)?;
    file.write_all(line)?;
    file.sync_data()?;
    Ok(offset)
}

/// Open under the store's read fence, then wait for the worker file alone.
pub(super) fn open_writer(root: &Path, stream: &str) -> CoreResult<(File, File, File)> {
    open_stream(root, stream, true, true)
}

pub(super) fn append_worker(handles: (File, File, File), line: &[u8]) -> CoreResult<u64> {
    use std::{
        fs::TryLockError,
        thread,
        time::{Duration, Instant},
    };
    let started = Instant::now();
    loop {
        match handles.2.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if started.elapsed() < Duration::from_secs(30) => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => return refuse("history_stream_busy"),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let (file, offset) = opened_writer(handles, true)?;
    let (mut file, offset) = separate_torn_tail(file, offset)?;
    file.write_all(line)?;
    file.sync_data()?;
    Ok(offset)
}

fn opened_writer(
    (root, directory, file): (File, File, File),
    create: bool,
) -> CoreResult<(File, u64)> {
    let offset = regular_file(&file, directory.metadata()?.uid())?.len();
    if create && offset == 0 {
        // The first writer, which may have lost the create race, makes the
        // directory entries durable before writing bytes and returning a reference.
        directory.sync_all()?;
        root.sync_all()?;
    }
    Ok((file, offset))
}

pub(super) fn locked_writer(root: &Path, stream: &str, create: bool) -> CoreResult<(File, u64)> {
    let handles = open_stream(root, stream, true, create)?;
    handles.2.lock()?;
    opened_writer(handles, create)
}

pub(super) fn reserve(root: &Path, stream: &str) -> CoreResult<(File, u64)> {
    // A worker producer may already be syncing this attempt elsewhere.
    // Never wait on it from a transaction holding the project write lock.
    let (file, offset) = if worker_stream_session_hash(stream).is_some() {
        let handles = open_writer(root, stream)?;
        match handles.2.try_lock() {
            Ok(()) => opened_writer(handles, true)?,
            Err(fs::TryLockError::WouldBlock) => return refuse("history_worker_file_busy"),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    } else {
        locked_writer(root, stream, true)?
    };
    separate_torn_tail(file, offset)
}

// Only journal::Batch writes these files, after BEGIN IMMEDIATE and (on
// format 13) acquisition of the project file writer. No producer or recovery
// stream can open this namespace for append. There is no second file lock.
pub(super) fn reserve_transaction_stream(root: &Path, stream: &str) -> CoreResult<(File, u64)> {
    let (file, offset) = opened_writer(open_writer(root, stream)?, true)?;
    separate_torn_tail(file, offset)
}

fn separate_torn_tail(mut file: File, mut offset: u64) -> CoreResult<(File, u64)> {
    if offset != 0 {
        let mut last = [0];
        file.read_exact_at(&mut last, offset - 1)?;
        if last != [b'\n'] {
            // Preserve offsets of prior records and keep the torn bytes out of
            // the next reference. The exclusive lock also covers the separator.
            file.write_all(b"\n")?;
            offset += 1;
        }
    }
    Ok((file, offset))
}

/// Read exactly the referenced range. Missing bytes or record boundaries are
/// errors, and a read never creates journal storage.
#[cfg(test)]
pub(super) fn read(root: &Path, stream: &str, offset: u64, len: usize) -> CoreResult<Vec<u8>> {
    read_range(&reader(root, stream)?, offset, len)
}
pub(super) fn reader(root: &Path, stream: &str) -> CoreResult<File> {
    let (_, directory, file) = open_stream(root, stream, false, false)?;
    regular_file(&file, directory.metadata()?.uid())?;
    Ok(file)
}
pub(super) fn read_range(file: &File, offset: u64, len: usize) -> CoreResult<Vec<u8>> {
    if len == 0 {
        return refuse("invalid_jsonl_reference");
    }
    // Published offsets are immutable. Never wait for a later append to the same file.
    let size = file.metadata()?.len();
    if offset.checked_add(len as u64).is_none_or(|end| end > size) {
        return refuse("jsonl_body_truncated");
    }
    if offset != 0 {
        let mut previous = [0];
        read_exact(file, &mut previous, offset - 1)?;
        if previous != [b'\n'] {
            return refuse("invalid_jsonl_record");
        }
    }
    let mut bytes = vec![0; len];
    read_exact(file, &mut bytes, offset)?;
    if !bytes.ends_with(b"\n") {
        return refuse("jsonl_body_truncated");
    }
    if bytes.contains(&0) {
        return refuse("invalid_jsonl_record");
    }
    Ok(bytes)
}

fn read_exact(file: &File, bytes: &mut [u8], offset: u64) -> CoreResult<()> {
    file.read_exact_at(bytes, offset).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            CoreError::Refused("jsonl_body_truncated")
        } else {
            error.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{symlink, PermissionsExt},
        sync::Barrier,
        thread,
    };

    const STREAM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const FIRST: &[u8] = b"{\"event\":1}\n";
    const NEXT: &[u8] = b"{\"event\":2}\n";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let project = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap();
            Self(crate::project_tmp::scratch(project, "history-jsonl-test").unwrap())
        }

        fn journal(&self) -> PathBuf {
            self.0.join(DIR).join(format!("{STREAM}.jsonl"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn concurrent_appends_return_exact_non_overlapping_records() {
        const WRITERS: usize = 6;
        const RECORDS: usize = 12;
        let scratch = Scratch::new();
        let start = Barrier::new(WRITERS);
        let root = &scratch.0;
        let mut references = thread::scope(|scope| {
            let writers = (0..WRITERS)
                .map(|writer| {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        (0..RECORDS)
                            .map(|record| {
                                let line = format!("{{\"writer\":{writer},\"record\":{record}}}\n");
                                let offset = append(root, STREAM, line.as_bytes()).unwrap();
                                (offset, line)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            writers
                .into_iter()
                .flat_map(|writer| writer.join().unwrap())
                .collect::<Vec<_>>()
        });
        references.sort_by_key(|(offset, _)| *offset);
        assert_eq!(references.len(), WRITERS * RECORDS);
        let mut end = 0;
        for (offset, line) in references {
            assert_eq!(offset, end);
            let bytes = read(root, STREAM, offset, line.len()).unwrap();
            assert_eq!(bytes, line.as_bytes());
            end += line.len() as u64;
        }
        assert_eq!(fs::metadata(scratch.journal()).unwrap().len(), end);
    }

    #[test]
    fn missing_and_torn_ranges_fail_closed_and_the_next_append_is_isolated() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        assert_eq!(
            read(root, STREAM, 0, 1).unwrap_err().code(),
            "jsonl_body_missing"
        );
        assert!(!root.join(DIR).exists());
        assert_eq!(append(root, STREAM, FIRST).unwrap(), 0);
        assert!(read(root, STREAM, 1, FIRST.len() - 1).is_err());
        assert!(read(root, STREAM, 0, FIRST.len() - 1).is_err());
        assert!(read(root, STREAM, u64::MAX, 1).is_err());

        let torn = b"{\"event\":";
        OpenOptions::new()
            .append(true)
            .open(scratch.journal())
            .unwrap()
            .write_all(torn)
            .unwrap();
        let torn_at = FIRST.len() as u64;
        assert!(read(root, STREAM, torn_at, torn.len()).is_err());
        assert!(read(root, STREAM, torn_at, torn.len() + 1).is_err());
        assert_eq!(read(root, STREAM, 0, FIRST.len()).unwrap(), FIRST);

        let offset = append(root, STREAM, NEXT).unwrap();
        assert_eq!(offset, torn_at + torn.len() as u64 + 1);
        assert_eq!(read(root, STREAM, offset, NEXT.len()).unwrap(), NEXT);
        assert_eq!(
            fs::read(scratch.journal()).unwrap(),
            [FIRST, torn, b"\n", NEXT].concat()
        );
    }

    #[test]
    fn journal_access_refuses_symlinks_hardlinks_and_open_permissions() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let directory = root.join(DIR);
        let elsewhere = root.join("elsewhere");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&elsewhere)
            .unwrap();
        symlink(&elsewhere, &directory).unwrap();
        assert!(append(root, STREAM, FIRST).is_err());
        assert!(read(root, STREAM, 0, FIRST.len()).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_file(&directory).unwrap();

        append(root, STREAM, FIRST).unwrap();
        let journal = scratch.journal();
        let target = elsewhere.join("target");
        fs::rename(&journal, &target).unwrap();
        symlink(&target, &journal).unwrap();
        assert!(append(root, STREAM, NEXT).is_err());
        assert!(read(root, STREAM, 0, FIRST.len()).is_err());
        fs::remove_file(&journal).unwrap();
        fs::hard_link(&target, &journal).unwrap();
        assert!(append(root, STREAM, NEXT).is_err());
        assert!(read(root, STREAM, 0, FIRST.len()).is_err());
        fs::remove_file(&target).unwrap();

        fs::set_permissions(&journal, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append(root, STREAM, NEXT).is_err());
        assert!(read(root, STREAM, 0, FIRST.len()).is_err());
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(append(root, STREAM, NEXT).is_err());
        assert!(read(root, STREAM, 0, FIRST.len()).is_err());
        assert_eq!(fs::read(&journal).unwrap(), FIRST);
    }
}

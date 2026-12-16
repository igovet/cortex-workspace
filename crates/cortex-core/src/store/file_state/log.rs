//! Durable transaction records for the file-backed project state.
//!
//! The caller serializes mutations and fences retirement against refresh. The
//! head publishes a synced prefix of the JSONL file. Bytes after that prefix
//! belong to an interrupted append and can be discarded. A concurrent reader
//! pins one head and reads only that immutable prefix.

use crate::{error::refuse, store::locks, CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

mod segment;
mod slots;
pub(super) use slots::enable_slots;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Cursor {
    head: Head,
    ends: std::collections::HashMap<String, u64>,
}

impl Cursor {
    pub(super) fn head_snapshot(&self) -> Head {
        self.head.clone()
    }

    pub(super) fn position(&self) -> (u64, u64, [u8; 32]) {
        (self.head.sequence, self.head.offset, self.head.digest)
    }
}

const DIRECTORY: &str = "file-state";
const LOG: &str = "transactions.jsonl";
const HEAD: &str = "head";
const NEXT_HEAD: &str = "head.next";
pub(super) const MAX_DELTA: usize = 128 * 1024 * 1024;
const MAX_PREFIX: u64 = 128;
const MAX_HEAD: u64 = 512;
const UNSAFE: &str = "unsafe_file_state_storage";
const CORRUPT: &str = "file_state_log_corrupt";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Head {
    sequence: u64,
    offset: u64,
    digest: [u8; 32],
}

// Resolve children through the open parent, as for the history journals. A
// directory name exchanged after validation cannot redirect a subsequent open.
fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_directory(path: &Path) -> CoreResult<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => CoreError::Refused(UNSAFE),
            _ => error.into(),
        })?;
    let metadata = file.metadata()?;
    if metadata.uid() != unsafe { libc::getuid() } || metadata.mode() & 0o077 != 0 {
        return refuse(UNSAFE);
    }
    Ok(file)
}

fn open_base(root: &Path, id: &str, create: bool) -> CoreResult<File> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return refuse("invalid_file_state_generation");
    }
    let parent = open_directory(root)?;
    locks::private_directory(root, false)?;
    let current = root.symlink_metadata()?;
    let opened = parent.metadata()?;
    if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
        return refuse(UNSAFE);
    }
    let path = descriptor_path(&parent).join(DIRECTORY);
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let base = open_directory(&path)?;
    if create {
        parent.sync_all()?;
    }
    Ok(base)
}

fn open_generation(root: &Path, id: &str) -> CoreResult<File> {
    let base = open_base(root, id, false)?;
    open_directory(&descriptor_path(&base).join(id))
}

fn file_entry(path: &Path, replacing: bool) -> CoreResult<File> {
    // O_PATH lets us reject links and special files before opening them for I/O.
    let entry = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = entry.metadata()?;
    if !metadata.is_file()
        || !(metadata.nlink() == 1 || replacing && metadata.nlink() == 0)
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
    {
        return refuse(UNSAFE);
    }
    Ok(entry)
}

fn open_file(directory: &File, name: &str, write: bool) -> CoreResult<File> {
    // A concurrent atomic head swap can unlink the pinned predecessor. Its
    // contents remain available through the descriptor until this read ends.
    let entry = file_entry(
        &descriptor_path(directory).join(name),
        name == HEAD || slots::sequence(name).is_some(),
    )?;
    Ok(OpenOptions::new()
        .read(true)
        .write(write)
        .open(descriptor_path(&entry))?)
}

fn new_file(directory: &File, name: &str) -> CoreResult<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(descriptor_path(directory).join(name))?)
}

fn missing(error: &CoreError) -> bool {
    matches!(error, CoreError::Io(error) if error.kind() == io::ErrorKind::NotFound)
}

fn rename_new(directory: &File, from: &str, to: &str) -> CoreResult<()> {
    let source = CString::new(from).map_err(|_| CoreError::Refused(UNSAFE))?;
    let target = CString::new(to).map_err(|_| CoreError::Refused(UNSAFE))?;
    let fd = directory.as_raw_fd();
    // SAFETY: fd is an open directory, and the two names live through the call.
    let result = unsafe {
        libc::renameat2(
            fd,
            source.as_ptr(),
            fd,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn unlink_file(directory: &File, name: &str) -> CoreResult<()> {
    let path = descriptor_path(directory).join(name);
    match file_entry(&path, false) {
        Ok(_) => fs::remove_file(path)?,
        Err(error) if missing(&error) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn clear_staging(base: &File, name: &str) -> CoreResult<()> {
    let path = descriptor_path(base).join(name);
    let directory = match open_directory(&path) {
        Ok(directory) => directory,
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    segment::clear(&directory)?;
    slots::cleanup(&directory, u64::MAX)?;
    for file in ["switch", NEXT_HEAD, HEAD, LOG] {
        unlink_file(&directory, file)?;
    }
    fs::remove_dir(path).map_err(Into::into)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskHead {
    sequence: u64,
    offset: u64,
    digest: [u8; 32],
    #[serde(default)]
    slots: bool,
}
fn read_head(directory: &File) -> CoreResult<(Head, bool)> {
    let mut bytes = Vec::new();
    open_file(directory, HEAD, false)?
        .take(MAX_HEAD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_HEAD {
        return refuse(CORRUPT);
    }
    let head: DiskHead = serde_json::from_slice(&bytes).map_err(|_| CoreError::Refused(CORRUPT))?;
    if head.sequence == 0 || head.offset == 0 {
        return refuse(CORRUPT);
    }
    Ok((
        Head {
            sequence: head.sequence,
            offset: head.offset,
            digest: head.digest,
        },
        head.slots,
    ))
}

fn write_head(directory: &File, name: &str, cursor: &Head, slots: bool) -> CoreResult<()> {
    let bytes = if slots {
        serde_json::to_vec(&DiskHead {
            sequence: cursor.sequence,
            offset: cursor.offset,
            digest: cursor.digest,
            slots: true,
        })?
    } else {
        serde_json::to_vec(cursor)?
    };
    let mut file = new_file(directory, name)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all().map_err(Into::into)
}

fn check_payload(payload: &[u8], snapshot: bool) -> CoreResult<()> {
    if payload.is_empty() || !snapshot && payload.len() > MAX_DELTA || payload.contains(&b'\n') {
        return refuse("invalid_file_state_record");
    }
    Ok(())
}

fn digest(id: &str, previous: &Head, sequence: u64, payload: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"cortex-file-state-v1\0");
    hash.update(id.as_bytes());
    hash.update(sequence.to_be_bytes());
    hash.update((payload.len() as u64).to_be_bytes());
    hash.update(previous.digest);
    hash.update(payload);
    hash.finalize().into()
}

fn hex_digest(digest: &[u8; 32]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut output = String::with_capacity(64);
    for &byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn write_record(file: &mut File, id: &str, previous: &Head, payload: &[u8]) -> CoreResult<Head> {
    let sequence = previous
        .sequence
        .checked_add(1)
        .ok_or(CoreError::Refused(CORRUPT))?;
    let digest = digest(id, previous, sequence, payload);
    let hex = hex_digest(&digest);
    let prefix = format!("[{sequence},{},\"{hex}\",", payload.len());
    let length = (prefix.len() + payload.len() + 2) as u64;
    let offset = previous
        .offset
        .checked_add(length)
        .ok_or(CoreError::Refused(CORRUPT))?;
    file.write_all(prefix.as_bytes())?;
    file.write_all(payload)?;
    file.write_all(b"]\n")?;
    Ok(Head {
        sequence,
        offset,
        digest,
    })
}

fn number(bytes: Option<&[u8]>) -> Option<u64> {
    let bytes = bytes?;
    if bytes.first() == Some(&b'0') && bytes.len() > 1 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub(super) enum Payload<'a> {
    Snapshot(&'a mut dyn Read),
    Delta(&'a [u8]),
}

// Hash exactly the bytes consumed by the row decoder. The enclosing replay
// transaction cannot commit until the digest and the record trailer agree.
struct Checked<R> {
    source: std::io::Take<R>,
    hash: Sha256,
    newline: bool,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.source.read(buf)?;
        self.hash.update(&buf[..n]);
        self.newline |= buf[..n].contains(&b'\n');
        Ok(n)
    }
}

fn read_record(
    reader: &mut impl BufRead,
    id: &str,
    previous: &Head,
    head: Option<&Head>,
    payload: &mut Vec<u8>,
    apply: &mut impl FnMut(Payload<'_>) -> CoreResult<()>,
) -> CoreResult<Head> {
    let mut prefix = Vec::with_capacity(MAX_PREFIX as usize);
    let mut bounded = Read::by_ref(reader).take(MAX_PREFIX);
    for _ in 0..3 {
        bounded.read_until(b',', &mut prefix)?;
    }
    let body = prefix
        .strip_prefix(b"[")
        .and_then(|bytes| bytes.strip_suffix(b","))
        .ok_or(CoreError::Refused(CORRUPT))?;
    let mut fields = body.splitn(3, |byte| *byte == b',');
    let sequence = number(fields.next()).ok_or(CoreError::Refused(CORRUPT))?;
    let length = number(fields.next()).ok_or(CoreError::Refused(CORRUPT))?;
    let fingerprint = fields
        .next()
        .and_then(|value| value.strip_prefix(b"\"")?.strip_suffix(b"\""))
        .filter(|value| value.len() == 64)
        .ok_or(CoreError::Refused(CORRUPT))?;
    let offset = previous
        .offset
        .checked_add(prefix.len() as u64)
        .and_then(|offset| offset.checked_add(length))
        .and_then(|offset| offset.checked_add(2))
        .ok_or(CoreError::Refused(CORRUPT))?;
    if previous.sequence.checked_add(1) != Some(sequence)
        || head.is_some_and(|h| sequence > h.sequence || offset > h.offset)
        || head.is_none() && length > 256
        || length == 0
        || sequence != 1 && length > MAX_DELTA as u64
    {
        return refuse(CORRUPT);
    }

    let digest = if sequence == 1 {
        let mut hash = Sha256::new();
        hash.update(b"cortex-file-state-v1\0");
        hash.update(id.as_bytes());
        hash.update(sequence.to_be_bytes());
        hash.update(length.to_be_bytes());
        hash.update(previous.digest);
        let mut checked = Checked {
            source: Read::by_ref(reader).take(length),
            hash,
            newline: false,
        };
        apply(Payload::Snapshot(&mut checked))?;
        if checked.source.limit() != 0 || checked.newline {
            return refuse(CORRUPT);
        }
        checked.hash.finalize().into()
    } else {
        payload.clear();
        if Read::by_ref(reader).take(length).read_to_end(payload)? as u64 != length
            || payload.contains(&b'\n')
        {
            return refuse(CORRUPT);
        }
        digest(id, previous, sequence, payload)
    };
    let mut suffix = [0; 2];
    reader.read_exact(&mut suffix)?;
    if suffix != *b"]\n" {
        return refuse(CORRUPT);
    }
    let expected = hex_digest(&digest);
    if fingerprint != expected.as_bytes() {
        return refuse(CORRUPT);
    }
    let next = Head {
        sequence,
        offset,
        digest,
    };
    if head.is_some_and(|h| (offset == h.offset || sequence == h.sequence) && next != *h) {
        return refuse(CORRUPT);
    }
    Ok(next)
}

/// Publish the initial snapshot and its head together. A retry of an interrupted
/// pre-publication create can discard that generation's staging directory.
#[cfg(test)]
pub(super) fn create(root: &Path, id: &str, snapshot: &[u8]) -> CoreResult<Cursor> {
    check_payload(snapshot, true)?;
    create_with(root, id, |file| {
        let head = write_record(file, id, &Head::default(), snapshot)?;
        file.sync_data()?;
        Ok(head)
    })
}

fn create_with(
    root: &Path,
    id: &str,
    write: impl FnOnce(&mut File) -> CoreResult<Head>,
) -> CoreResult<Cursor> {
    let base = open_base(root, id, true)?;
    match open_directory(&descriptor_path(&base).join(id)) {
        Ok(_) => return refuse("file_state_generation_exists"),
        Err(error) if missing(&error) => {}
        Err(error) => return Err(error),
    }
    let staged = format!(".{id}.init");
    clear_staging(&base, &staged)?;
    let path = descriptor_path(&base).join(&staged);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let result = (|| {
        let directory = open_directory(&path)?;
        let mut file = new_file(&directory, LOG)?;
        let cursor = write(&mut file)?;
        write_head(&directory, HEAD, &cursor, true)?;
        directory.sync_all()?;
        rename_new(&base, &staged, id)?;
        base.sync_all()?;
        Ok(Cursor {
            head: cursor,
            ends: Default::default(),
        })
    })();
    if result.is_err() {
        let _ = clear_staging(&base, &staged);
    }
    result
}

// Count and hash while serializing instead of allocating two entire copies
// of the database. The source transaction is pinned for both passes.
struct Sink<W> {
    inner: W,
    hash: Sha256,
    size: u64,
}
impl<W: Write> Write for Sink<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(data)?;
        self.hash.update(&data[..n]);
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
pub(super) fn measure(
    db: &rusqlite::Connection,
    catalog: &super::rows::Catalog,
) -> CoreResult<(u64, [u8; 32])> {
    let mut sink = Sink {
        inner: std::io::sink(),
        hash: Sha256::new(),
        size: 0,
    };
    catalog.write_snapshot(db, &mut sink)?;
    Ok((sink.size, sink.hash.finalize().into()))
}

pub(super) fn create_snapshot(
    root: &Path,
    id: &str,
    db: &rusqlite::Connection,
    catalog: &super::rows::Catalog,
    length: u64,
) -> CoreResult<Cursor> {
    create_with(root, id, |file| {
        let prefix = format!("[1,{length},\"");
        file.write_all(prefix.as_bytes())?;
        file.write_all(&[b'0'; 64])?;
        file.write_all(b"\",")?;
        let mut hash = Sha256::new();
        hash.update(b"cortex-file-state-v1\0");
        hash.update(id.as_bytes());
        hash.update(1u64.to_be_bytes());
        hash.update(length.to_be_bytes());
        hash.update([0; 32]);
        let mut sink = Sink {
            inner: &mut *file,
            hash,
            size: 0,
        };
        catalog.write_snapshot(db, &mut sink)?;
        if sink.size != length {
            return refuse(CORRUPT);
        }
        let digest = sink.hash.finalize().into();
        file.write_all(b"]\n")?;
        let offset = file.stream_position()?;
        file.seek(SeekFrom::Start(prefix.len() as u64))?;
        file.write_all(hex_digest(&digest).as_bytes())?;
        file.sync_data()?;
        Ok(Head {
            sequence: 1,
            offset,
            digest,
        })
    })
}

#[cfg(test)]
pub(super) fn append(root: &Path, id: &str, cursor: &mut Cursor, delta: &[u8]) -> CoreResult<()> {
    append_routed(root, id, cursor, None, delta)
}

fn seek_committed(file: &mut File, offset: u64) -> CoreResult<()> {
    let length = file.metadata()?.len();
    if length < offset {
        return refuse(CORRUPT);
    }
    if length > offset {
        file.set_len(offset)?;
    }
    file.seek(SeekFrom::Start(offset))?;
    Ok(())
}

/// Append from the exact published head. A caller catching a durability error
/// must refresh before retrying: a failed directory sync can follow publication.
#[cfg(test)]
pub(super) fn append_routed(
    root: &Path,
    id: &str,
    cursor: &mut Cursor,
    task: Option<&str>,
    delta: &[u8],
) -> CoreResult<()> {
    publish_routed(root, id, cursor, [(task, delta)], || Ok(()))
}

/// The projection cursor must stay at the prior committed record when its
/// disposable SQL transaction fails. Refresh then replays the durable delta.
pub(super) fn publish_routed<'a>(
    root: &Path,
    id: &str,
    cursor: &mut Cursor,
    deltas: impl IntoIterator<Item = (Option<&'a str>, &'a [u8])>,
    project: impl FnOnce() -> CoreResult<()>,
) -> CoreResult<()> {
    let directory = open_generation(root, id)?;
    let (base, enabled) = read_head(&directory)?;
    let mut file = open_file(&directory, LOG, true)?;
    let head = slots::fold(&directory, &mut file, id, &base, enabled, &cursor.head)?;
    let mut pending = segment::Pending::default();
    let mut next = head.clone();
    for (task, delta) in deltas {
        check_payload(delta, false)?;
        let reference = task
            .map(|task| pending.prepare(&directory, cursor, task, delta))
            .transpose()?;
        let encoded = reference.as_ref().map(serde_json::to_vec).transpose()?;
        next = write_record(&mut file, id, &next, encoded.as_deref().unwrap_or(delta))?;
    }
    if next == head {
        return refuse("invalid_file_state_record");
    }
    pending.sync(&directory)?;
    publish_head(&directory, &file, &next, enabled)?;
    // The durable head makes every promoted slot redundant. Initialize
    // retries interrupted cleanup without replaying the transaction.
    let _ = slots::retire(&directory, base.sequence, head.sequence);
    project()?;
    pending.advance(cursor);
    cursor.head = next;
    Ok(())
}

fn publish_head(directory: &File, file: &File, next: &Head, slots: bool) -> CoreResult<()> {
    file.sync_data()?;
    unlink_file(directory, NEXT_HEAD)?;
    write_head(directory, NEXT_HEAD, next, slots)?;
    let path = descriptor_path(directory);
    fs::rename(path.join(NEXT_HEAD), path.join(HEAD))?;
    directory.sync_all()?;
    Ok(())
}

pub(super) struct Activity {
    directory: File,
    _pending: segment::Pending,
    reference: segment::Reference,
}

impl Activity {
    pub(super) fn lock(root: &Path, id: &str, task: &str) -> CoreResult<locks::AccessLock> {
        let directory = open_generation(root, id)?;
        let name = format!("activity-{}.lock", crate::digest(task.as_bytes()));
        locks::AccessLock::acquire(
            &descriptor_path(&directory).join(name),
            true,
            true,
            std::time::Duration::ZERO,
        )
    }

    pub(super) fn offset(cursor: &Cursor, task: &str) -> u64 {
        cursor
            .ends
            .get(&crate::digest(task.as_bytes()))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn stage(
        root: &Path,
        id: &str,
        task: &str,
        offset: u64,
        data: &[u8],
    ) -> CoreResult<Self> {
        check_payload(data, false)?;
        let directory = open_generation(root, id)?;
        let mut pending = segment::Pending::default();
        let key = crate::digest(task.as_bytes());
        let reference = pending.stage_task(&directory, key, offset, task, data)?;
        pending.sync(&directory)?;
        Ok(Self {
            directory,
            _pending: pending,
            reference,
        })
    }
}

pub(super) struct Changes<'a> {
    directory: File,
    file: File,
    id: &'a str,
    head: Head,
    tip: u64,
    cursor: &'a Cursor,
}

// Avoid taking a projection write transaction for an unchanged head.
pub(super) fn changes<'a>(
    root: &Path,
    id: &'a str,
    cursor: &'a Cursor,
) -> CoreResult<Option<Changes<'a>>> {
    let directory = open_generation(root, id)?;
    let (head, tip) = slots::snapshot(&directory, &cursor.head)?;
    let file = open_file(&directory, LOG, false)?;
    if file.metadata()?.len() < head.offset
        || cursor.head.sequence > tip
        || (cursor.head.sequence == head.sequence && cursor.head != head)
    {
        return refuse(CORRUPT);
    }
    if cursor.head.sequence == tip {
        return Ok(None);
    }
    Ok(Some(Changes {
        directory,
        file,
        id,
        head,
        tip,
        cursor,
    }))
}

impl<'a> Changes<'a> {
    /// Replay from the start through an already verified logical tail, even
    /// if another task has since appended a slot or the writer absorbed it.
    pub(super) fn through(
        root: &Path,
        id: &'a str,
        tip: &Cursor,
        empty: &'a Cursor,
    ) -> CoreResult<Self> {
        let directory = open_generation(root, id)?;
        let (current, _) = read_head(&directory)?;
        if current.sequence == tip.head.sequence && current != tip.head {
            return refuse(CORRUPT);
        }
        let head = if current.sequence > tip.head.sequence {
            tip.head.clone()
        } else {
            current
        };
        let file = open_file(&directory, LOG, false)?;
        if file.metadata()?.len() < head.offset {
            return refuse(CORRUPT);
        }
        Ok(Self {
            directory,
            file,
            id,
            head,
            tip: tip.head.sequence,
            cursor: empty,
        })
    }

    /// Read the same pinned prefix again with a different visitor.
    pub(super) fn duplicate(&self) -> CoreResult<Changes<'a>> {
        Ok(Changes {
            directory: self.directory.try_clone()?,
            file: self.file.try_clone()?,
            id: self.id,
            head: self.head.clone(),
            tip: self.tip,
            cursor: self.cursor,
        })
    }

    /// Stage only offsets touched since the prior head. The caller adopts
    /// these offsets only after committing the entire replay transaction.
    pub(super) fn read(
        self,
        mut apply: impl FnMut(Payload<'_>) -> CoreResult<()>,
    ) -> CoreResult<Cursor> {
        let Self {
            directory,
            mut file,
            id,
            head,
            tip,
            cursor,
        } = self;
        let mut next = Cursor {
            head: cursor.head.clone(),
            ends: Default::default(),
        };
        file.seek(SeekFrom::Start(cursor.head.offset))?;
        let mut reader =
            BufReader::new((&mut file).take(head.offset.saturating_sub(cursor.head.offset)));
        let mut payload = Vec::new();
        while next.head.sequence < tip {
            let slot = next.head.sequence >= head.sequence;
            next.head = if slot {
                slots::read(&directory, id, &next.head, &mut payload)?
            } else {
                read_record(
                    &mut reader,
                    id,
                    &next.head,
                    Some(&head),
                    &mut payload,
                    &mut apply,
                )?
            };
            if next.head.sequence != 1 {
                let reference = segment::resolve(&directory, cursor, &next, &mut payload)?;
                if slot && !super::activity::is_record(&payload) {
                    return refuse(CORRUPT);
                }
                if super::activity::is_record(&payload) {
                    let key = reference.as_ref().ok_or(CoreError::Refused(CORRUPT))?.key();
                    super::activity::check_key(&payload, key)?;
                }
                apply(Payload::Delta(&payload))?;
                if let Some(reference) = reference {
                    reference.advance(&mut next);
                }
            }
        }
        if next.head.sequence < head.sequence
            || (next.head.sequence == head.sequence && next.head != head)
        {
            return refuse(CORRUPT);
        }
        Ok(next)
    }
}

impl Cursor {
    pub(super) fn advance(&mut self, next: Cursor) {
        self.head = next.head;
        self.ends.extend(next.ends);
    }
}

/// Leave a durable hint before switching the selector, even if a crash or
/// failed cleanup leaves the old generation readable.
pub(super) fn mark_switch(root: &Path, id: &str) -> CoreResult<()> {
    let dir = open_generation(root, id)?;
    match new_file(&dir, "switch") {
        Ok(file) => file.sync_all()?,
        Err(CoreError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            open_file(&dir, "switch", false)?;
        }
        Err(e) => return Err(e),
    }
    dir.sync_all().map_err(Into::into)
}

pub(super) fn clear_switch(root: &Path, id: &str) -> CoreResult<()> {
    let dir = open_generation(root, id)?;
    unlink_file(&dir, "switch")?;
    dir.sync_all()?;
    Ok(())
}

/// Retire the exact generation before reclaiming its files. If removal is
/// interrupted, a retry completes cleanup of the same retired generation.
pub(super) fn remove(root: &Path, id: &str) -> CoreResult<()> {
    let base = match open_base(root, id, false) {
        Ok(base) => base,
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let retired = format!(".{id}.retired");
    // Make any retirement from a failed previous call durable before unlinking.
    base.sync_all()?;
    clear_staging(&base, &retired)?;
    match open_directory(&descriptor_path(&base).join(id)) {
        Ok(_) => {
            rename_new(&base, id, &retired)?;
            base.sync_all()?;
            clear_staging(&base, &retired)?;
        }
        Err(error) if missing(&error) => {}
        Err(error) => return Err(error),
    }
    clear_staging(&base, &format!(".{id}.init"))?;
    base.sync_all().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{symlink, FileExt, PermissionsExt},
        sync::Barrier,
        thread,
    };

    pub(super) const ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "11111111111111111111111111111111";
    pub(super) const SNAPSHOT: &[u8] = br#"{"rows":[1,2],"text":"x"}"#;
    pub(super) const DELTA: &[u8] = br#"{"rows":[3,4],"text":"y"}"#;

    pub(super) struct Scratch(pub(super) PathBuf);

    impl Scratch {
        pub(super) fn new() -> Self {
            let project = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap();
            Self(crate::project_tmp::scratch(project, "file-state-log").unwrap())
        }

        pub(super) fn generation(&self) -> PathBuf {
            self.0.join(DIRECTORY).join(ID)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    pub(super) fn replay(root: &Path, cursor: &mut Cursor) -> CoreResult<Vec<Vec<u8>>> {
        let mut records = Vec::new();
        let Some(changes) = changes(root, ID, cursor)? else {
            return Ok(records);
        };
        let next = changes.read(|payload| {
            let mut bytes = Vec::new();
            match payload {
                Payload::Snapshot(reader) => {
                    reader.read_to_end(&mut bytes)?;
                }
                Payload::Delta(data) => bytes.extend_from_slice(data),
            }
            records.push(bytes);
            Ok(())
        })?;
        cursor.advance(next);
        Ok(records)
    }

    #[test]
    fn cursor_replays_only_unseen_records_and_stale_append_is_refused() {
        let scratch = Scratch::new();
        let mut writer = create(&scratch.0, ID, SNAPSHOT).unwrap();
        let mut reader = writer.clone();
        let mut empty = Cursor::default();
        assert_eq!(replay(&scratch.0, &mut empty).unwrap(), [SNAPSHOT]);
        append(&scratch.0, ID, &mut writer, DELTA).unwrap();
        assert_eq!(
            append(&scratch.0, ID, &mut reader, DELTA)
                .unwrap_err()
                .code(),
            "file_state_log_head_changed"
        );
        assert_eq!(replay(&scratch.0, &mut reader).unwrap(), [DELTA]);
        assert_eq!(reader, writer);
        assert!(replay(&scratch.0, &mut reader).unwrap().is_empty());
        assert_eq!(
            create(&scratch.0, ID, SNAPSHOT).unwrap_err().code(),
            "file_state_generation_exists"
        );
    }

    #[test]
    fn segmented_append_keeps_inline_history_and_replaces_interrupted_tail() {
        let scratch = Scratch::new();
        let mut writer = create(&scratch.0, ID, SNAPSHOT).unwrap();
        append(&scratch.0, ID, &mut writer, DELTA).unwrap();
        let directory = open_generation(&scratch.0, ID).unwrap();
        let mut log = open_file(&directory, LOG, true).unwrap();
        log.seek(SeekFrom::Start(writer.head.offset)).unwrap();
        let unpublished = write_record(&mut log, ID, &writer.head, b"null").unwrap();
        write_head(&directory, NEXT_HEAD, &unpublished, true).unwrap();
        log.write_all(b"[4,100,\"torn").unwrap();
        let mut reader = Cursor::default();
        assert_eq!(replay(&scratch.0, &mut reader).unwrap(), [SNAPSHOT, DELTA]);
        assert_eq!(reader, writer);

        let segmented = br#"{"rows":[5],"text":"new"}"#;
        append_routed(&scratch.0, ID, &mut reader, Some("task"), segmented).unwrap();
        assert_eq!(log.metadata().unwrap().len(), reader.head.offset);
        assert_eq!(replay(&scratch.0, &mut writer).unwrap(), [segmented]);
        assert_eq!(reader, writer);
        assert_eq!(
            replay(&scratch.0, &mut Cursor::default()).unwrap(),
            [SNAPSHOT, DELTA, segmented]
        );
    }

    #[test]
    fn interrupted_initial_publish_leaves_only_recoverable_staging() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let base = open_base(root, ID, true).unwrap();
        let staging = descriptor_path(&base).join(format!(".{ID}.init"));
        fs::DirBuilder::new().mode(0o700).create(&staging).unwrap();
        let directory = open_directory(&staging).unwrap();
        new_file(&directory, LOG)
            .unwrap()
            .write_all(b"partial")
            .unwrap();
        assert!(missing(&replay(root, &mut Cursor::default()).unwrap_err()));
        create(root, ID, SNAPSHOT).unwrap();
        assert_eq!(replay(root, &mut Cursor::default()).unwrap(), [SNAPSHOT]);
        assert!(!staging.exists());
    }

    #[test]
    fn committed_truncation_or_payload_corruption_fails_closed() {
        let scratch = Scratch::new();
        let first = create(&scratch.0, ID, SNAPSHOT).unwrap();
        let mut writer = first.clone();
        append(&scratch.0, ID, &mut writer, DELTA).unwrap();
        let directory = open_generation(&scratch.0, ID).unwrap();
        let log = open_file(&directory, LOG, true).unwrap();
        log.write_all_at(b"!", writer.head.offset - DELTA.len() as u64 - 2)
            .unwrap();
        let mut reader = first;
        assert_eq!(replay(&scratch.0, &mut reader).unwrap_err().code(), CORRUPT);
        assert_eq!(reader.head.sequence, 1);
        log.set_len(writer.head.offset - 1).unwrap();
        assert_eq!(replay(&scratch.0, &mut reader).unwrap_err().code(), CORRUPT);
        assert_eq!(
            replay(&scratch.0, &mut writer.clone()).unwrap_err().code(),
            CORRUPT
        );
        assert_eq!(
            append(&scratch.0, ID, &mut writer, DELTA)
                .unwrap_err()
                .code(),
            CORRUPT
        );
    }

    #[test]
    fn atomic_head_swaps_allow_concurrent_incremental_reads() {
        let scratch = Scratch::new();
        let mut writer = create(&scratch.0, ID, SNAPSHOT).unwrap();
        let start = Barrier::new(2);
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                start.wait();
                for number in 0..50 {
                    append(&scratch.0, ID, &mut writer, number.to_string().as_bytes()).unwrap();
                }
            });
            let mut reader = Cursor::default();
            let mut received = Vec::new();
            start.wait();
            loop {
                received.extend(replay(&scratch.0, &mut reader).unwrap());
                if worker.is_finished() {
                    break;
                }
                thread::yield_now();
            }
            worker.join().unwrap();
            received.extend(replay(&scratch.0, &mut reader).unwrap());
            assert_eq!(received[0], SNAPSHOT);
            assert_eq!(
                received[1..],
                (0..50)
                    .map(|number| number.to_string().into_bytes())
                    .collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn generation_and_files_are_private_and_links_are_refused() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        create(root, ID, SNAPSHOT).unwrap();
        let generation = scratch.generation();
        for path in [root.join(DIRECTORY), generation.clone()] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o700);
        }
        for path in [generation.join(HEAD), generation.join(LOG)] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
        }
        let outside = root.join("other");
        fs::write(&outside, b"owner data").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let log = generation.join(LOG);
        fs::remove_file(&log).unwrap();
        symlink(&outside, &log).unwrap();
        assert_eq!(
            replay(root, &mut Cursor::default()).unwrap_err().code(),
            UNSAFE
        );
        fs::remove_file(&log).unwrap();
        fs::hard_link(&outside, &log).unwrap();
        assert_eq!(
            replay(root, &mut Cursor::default()).unwrap_err().code(),
            UNSAFE
        );
        assert_eq!(fs::read(outside).unwrap(), b"owner data");
    }

    #[test]
    fn retirement_cleanup_only_removes_the_named_generation() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        create(root, ID, SNAPSHOT).unwrap();
        create(root, OTHER, SNAPSHOT).unwrap();
        let base = open_base(root, ID, false).unwrap();
        let retired = format!(".{ID}.retired");
        // A previous remover moved the generation but did not unlink its files.
        rename_new(&base, ID, &retired).unwrap();
        remove(root, ID).unwrap();
        remove(root, ID).unwrap();
        assert!(!scratch.generation().exists());
        assert!(!root.join(DIRECTORY).join(retired).exists());
        let other = root.join(DIRECTORY).join(OTHER);
        assert!(other.join(LOG).exists());
        remove(root, OTHER).unwrap();
        assert!(!other.exists());
    }
}

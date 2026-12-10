//! Page-streaming reads of large project text files with a content-hash cache.
//!
//! A read returns one page, so the whole file is not loaded to return it. The hash
//! and line count the coverage binding needs are computed once per exact file state
//! (device, inode, size, mode, mtime and ctime in nanoseconds) and cached; any change
//! of that state is a cache miss. A state whose newest timestamp is still within
//! [`racy_window`] of now is never cached, because a second write in the same
//! timestamp tick could leave the identity unchanged.
use super::{file_identity, CoreError, CoreResult};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
    sync::{Mutex, OnceLock},
};

const CHUNK: usize = 64 * 1024;
const CACHE_ENTRIES: usize = 512;
/// How recent a file state's newest timestamp may be for the state still to be uncacheable.
const RACY_NS: u64 = 2_000_000_000;
static CACHE: OnceLock<Mutex<HashMap<[u64; 8], Scan>>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    /// Full-file scans and window bytes consumed by this thread (test observation).
    pub(super) static SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static RACY: std::cell::Cell<u64> = const { std::cell::Cell::new(RACY_NS) };
    pub(super) static WINDOW_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Content facts of one exact file state.
#[derive(Clone)]
pub(super) struct Scan {
    pub(super) hash: String,
    pub(super) total_lines: usize,
    /// Valid UTF-8 without a NUL byte.
    pub(super) text: bool,
}

#[cfg(test)]
pub(super) fn set_racy_window_ns(ns: u64) {
    RACY.with(|n| n.set(ns));
}

fn racy_ns() -> u64 {
    #[cfg(test)]
    return RACY.with(|n| n.get());
    #[cfg(not(test))]
    RACY_NS
}

fn settled(identity: &[u64; 8]) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    let stamp = |secs: u64, nanos: u64| i128::from(secs as i64) * 1_000_000_000 + i128::from(nanos);
    let newest = stamp(identity[4], identity[5]).max(stamp(identity[6], identity[7]));
    now - newest > i128::from(racy_ns())
}

fn changed() -> CoreError {
    CoreError::Refused("project_unobservable_changed_while_reading")
}

/// The scan of the exact state `file` is in now: cached, or one streaming pass.
pub(super) fn scan(file: &File, identity: [u64; 8]) -> CoreResult<Scan> {
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&identity).cloned()) {
        return Ok(hit);
    }
    #[cfg(test)]
    SCANS.with(|n| n.set(n.get() + 1));
    let mut hasher = Sha256::new();
    let (mut total, mut newlines, mut last) = (0u64, 0usize, b'\n');
    let (mut text, mut pending) = (true, Vec::<u8>::new());
    let mut chunk = vec![0u8; CHUNK];
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        let data = &chunk[..n];
        hasher.update(data);
        total += n as u64;
        newlines += data.iter().filter(|b| **b == b'\n').count();
        last = data[n - 1];
        if text {
            if data.contains(&0) {
                text = false;
                continue;
            }
            pending.extend_from_slice(data);
            match std::str::from_utf8(&pending) {
                Ok(_) => pending.clear(),
                Err(e) if e.error_len().is_none() => {
                    pending.drain(..e.valid_up_to());
                }
                Err(_) => text = false,
            }
        }
    }
    if !pending.is_empty() {
        text = false;
    }
    if total != identity[2] || file_identity(&file.metadata()?) != identity {
        return Err(changed());
    }
    let found = Scan {
        hash: format!("{:x}", hasher.finalize()),
        total_lines: newlines + usize::from(total > 0 && last != b'\n'),
        text,
    };
    if settled(&identity) {
        if let Ok(mut cache) = cache.lock() {
            if cache.len() >= CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(identity, found.clone());
        }
    }
    Ok(found)
}

/// The first bytes, enough to sniff an image type.
pub(super) fn head(file: &File) -> CoreResult<Vec<u8>> {
    let mut head = vec![0u8; 12];
    let mut filled = 0;
    while filled < head.len() {
        let n = file.read_at(&mut head[filled..], filled as u64)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    head.truncate(filled);
    Ok(head)
}

/// At most `limit` lines from 0-based line `skip`, read from the start of the file
/// without holding the lines before it. Stops once `full` reports that the window
/// holds every line a page can reach (see `page_window_full`).
pub(super) fn window(
    file: &File,
    skip: usize,
    limit: usize,
    mut full: impl FnMut(usize, &str) -> bool,
) -> CoreResult<Vec<String>> {
    let mut reader = BufReader::with_capacity(CHUNK, file);
    reader.seek(SeekFrom::Start(0))?;
    for _ in 0..skip {
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                return Ok(Vec::new());
            }
            match available.iter().position(|b| *b == b'\n') {
                Some(at) => {
                    #[cfg(test)]
                    WINDOW_BYTES.with(|n| n.set(n.get() + at as u64 + 1));
                    reader.consume(at + 1);
                    break;
                }
                None => {
                    let all = available.len();
                    #[cfg(test)]
                    WINDOW_BYTES.with(|n| n.set(n.get() + all as u64));
                    reader.consume(all);
                }
            }
        }
    }
    let mut lines = Vec::new();
    while lines.len() < limit {
        let mut raw = Vec::new();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        #[cfg(test)]
        WINDOW_BYTES.with(|n| n.set(n.get() + raw.len() as u64));
        let line = String::from_utf8(raw).map_err(|_| changed())?;
        let done = full(lines.len(), &line);
        lines.push(line);
        if done {
            break;
        }
    }
    Ok(lines)
}

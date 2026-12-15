//! Verified journal slices shared only within one read snapshot.

use super::files;
use crate::{CoreError, CoreResult};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i128,
    ctime: i128,
}

#[derive(Hash, PartialEq, Eq)]
struct Key {
    stream: String,
    offset: u64,
    len: usize,
    digest: String,
    seq: i64,
    kind: String,
}

#[derive(Default)]
struct Page {
    readers: Vec<Reader>,
    entries: HashMap<Key, (Identity, String)>,
    bytes: usize,
}

// A snapshot holds the store access fence. Reuse up to eight validated
// descriptors across the page, then drop them before releasing the fence.
type Reader = (PathBuf, String, Rc<File>);
thread_local! { static PAGES:RefCell<Vec<Page>> = const { RefCell::new(Vec::new()) }; }
pub(in crate::store) struct ReadScope;
impl ReadScope {
    pub(in crate::store) fn start() -> Self {
        PAGES.with_borrow_mut(|stack| stack.push(Page::default()));
        Self
    }
}
impl Drop for ReadScope {
    fn drop(&mut self) {
        PAGES.with_borrow_mut(|stack| {
            stack.pop();
        });
    }
}
fn reader(root: &Path, stream: &str) -> CoreResult<Rc<File>> {
    PAGES.with_borrow_mut(|stack| {
        let Some(slot) = stack.last_mut().map(|page| &mut page.readers) else {
            return files::reader(root, stream).map(Rc::new);
        };
        if let Some((_, _, file)) = slot
            .iter()
            .find(|(path, key, _)| path == root && key == stream)
        {
            return Ok(file.clone());
        }
        if slot.len() >= 8 {
            slot.remove(0);
        }
        let file = Rc::new(files::reader(root, stream)?);
        slot.push((root.to_owned(), stream.to_owned(), file.clone()));
        Ok(file)
    })
}
fn identity(file: &File) -> CoreResult<Identity> {
    let m = file.metadata()?;
    if m.nlink() != 1 || m.mode() & 0o077 != 0 {
        return Err(CoreError::Refused("unsafe_storage"));
    }
    Ok(Identity {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        ctime: (m.ctime() as i128) * 1_000_000_000 + m.ctime_nsec() as i128,
        mtime: (m.mtime() as i128) * 1_000_000_000 + m.mtime_nsec() as i128,
    })
}

/// Cache decoded bodies only after checking both the exact line digest and
/// the row binding. Never cache staged bytes from a writer savepoint.
pub(super) fn get(
    root: &Path,
    stream: &str,
    offset: u64,
    len: usize,
    digest: &str,
    binding: (i64, &str),
    decode: impl FnOnce(&[u8]) -> CoreResult<String>,
) -> CoreResult<String> {
    if !files::valid_name(stream) {
        return Err(CoreError::Refused("journal_stream_invalid"));
    }
    if let Some(data) = super::batch::staged(root, stream, offset, len) {
        if crate::digest(&data) != digest {
            return Err(CoreError::Refused("journal_digest_mismatch"));
        }
        return decode(&data);
    }
    let file = reader(root, stream)?;
    let before = identity(&file)?;
    let key = Key {
        stream: stream.to_owned(),
        offset,
        len,
        digest: digest.to_ascii_lowercase(),
        seq: binding.0,
        kind: binding.1.to_owned(),
    };

    let hit = PAGES.with_borrow(|stack| {
        let (identity, body) = stack.last()?.entries.get(&key)?;
        (*identity == before).then(|| body.clone())
    });
    if let Some(body) = hit {
        return Ok(body);
    }

    let data = files::read_range(&file, offset, len)?;
    let after = identity(&file)?;
    if (before.dev, before.ino) != (after.dev, after.ino) || after.size < before.size {
        return Err(CoreError::Refused("journal_changed"));
    }
    let actual = format!("{:x}", Sha256::digest(&data));
    if actual != key.digest {
        return Err(CoreError::Refused("journal_digest_mismatch"));
    }
    let out = decode(&data)?;
    if before == after && out.len() <= MAX_BYTES {
        PAGES.with_borrow_mut(|stack| {
            let Some(page) = stack.last_mut() else { return };
            if page.entries.len() >= MAX_ENTRIES || page.bytes + out.len() > MAX_BYTES {
                return;
            }
            if let Some((_, old)) = page.entries.insert(key, (after, out.clone())) {
                page.bytes -= old.len();
            }
            page.bytes += out.len();
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::Scratch;
    use super::*;
    use std::{fs, io::Write};

    fn get(root: &Path, stream: &str, offset: u64, len: usize, hash: &str) -> CoreResult<Vec<u8>> {
        super::get(root, stream, offset, len, hash, (0, "fixture"), |line| {
            Ok(String::from_utf8(line.to_vec()).unwrap())
        })
        .map(String::into_bytes)
    }

    #[test]
    fn decoded_bodies_live_only_for_one_snapshot() -> CoreResult<()> {
        let root = Scratch::new();
        let stream = "a".repeat(64);
        files::append(&root.0, &stream, b"hello\n")?;
        let hash = crate::digest(b"hello\n");
        let decodes = std::cell::Cell::new(0);
        let read = || {
            super::get(&root.0, &stream, 0, 6, &hash, (0, "fixture"), |line| {
                decodes.set(decodes.get() + 1);
                Ok(String::from_utf8(line.to_vec()).unwrap())
            })
        };
        for expected in 1..=2 {
            let _scope = ReadScope::start();
            assert_eq!(read()?, "hello\n");
            assert_eq!(read()?, "hello\n");
            assert_eq!(decodes.get(), expected);
        }
        PAGES.with_borrow(|stack| assert!(stack.is_empty()));
        read()?;
        read()?;
        assert_eq!(decodes.get(), 4);
        Ok(())
    }

    #[test]
    fn validates_digest_and_file_replacement() {
        let root = Scratch::new();
        let root = &root.0;
        let _scope = ReadScope::start();
        let dir = root.join("history-jsonl");

        let stream = "a".repeat(64);
        let p = dir.join(format!("{stream}.jsonl"));
        files::append(root, &stream, b"hello\n").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"hello\n"));
        assert_eq!(&*get(&root, &stream, 0, 6, &digest).unwrap(), b"hello\n");
        assert!(get(&root, &stream, 0, 6, "00").is_err());
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        f.write_all(b"world\n").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"world\n"));
        assert_eq!(&*get(&root, &stream, 0, 6, &digest).unwrap(), b"world\n");
        assert!(get(root, &stream, 0, 6, &crate::digest(b"hello\n")).is_err());
    }
}

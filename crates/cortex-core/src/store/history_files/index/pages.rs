//! Write-combining cache only for the first, unpublished replay. Live
//! snapshots use the same file directly and never take this cache's lock.
//! New pages start blank. A displaced page must read back in full.
use super::BAD;
use crate::CoreResult;
use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::FileExt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

const SIZE: usize = 4096;
const LIMIT: usize = 128;

struct Page {
    bytes: Box<[u8; SIZE]>,
    used: u64,
    dirty: bool,
}
impl Page {
    fn flush(&mut self, file: &File, offset: u64) -> CoreResult<()> {
        if self.dirty {
            file.write_all_at(self.bytes.as_slice(), offset)?;
            self.dirty = false;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Cache {
    pages: HashMap<u64, Page>,
    next: u64,
    clock: u64,
}

impl Cache {
    fn page(&mut self, file: &File, start: u64) -> CoreResult<&mut Page> {
        self.clock += 1;
        if !self.pages.contains_key(&start) {
            let mut page = if self.pages.len() == LIMIT {
                let key = *self.pages.iter().min_by_key(|(_, p)| p.used).ok_or(BAD)?.0;
                let mut page = self.pages.remove(&key).ok_or(BAD)?;
                page.flush(file, key)?;
                page
            } else {
                Page {
                    bytes: Box::new([0; SIZE]),
                    used: 0,
                    dirty: false,
                }
            };
            if start == self.next {
                self.next += SIZE as u64;
                page.bytes.fill(0);
            } else if start < self.next {
                file.read_exact_at(page.bytes.as_mut_slice(), start)?;
            } else {
                return Err(BAD);
            }
            self.pages.insert(start, page);
        }
        let page = self.pages.get_mut(&start).ok_or(BAD)?;
        page.used = self.clock;
        Ok(page)
    }

    fn visit(
        &mut self,
        file: &File,
        mut offset: u64,
        len: usize,
        mut visit: impl FnMut(&mut Page, usize, usize, usize),
    ) -> CoreResult<()> {
        let mut done = 0;
        while done < len {
            let at = offset as usize % SIZE;
            let n = (SIZE - at).min(len - done);
            let page = self.page(file, offset - at as u64)?;
            visit(page, at, done, n);
            offset += n as u64;
            done += n;
        }
        Ok(())
    }
}

pub(super) struct Storage {
    file: File,
    bootstrap: AtomicBool,
    dirty: AtomicBool,
    cache: Mutex<Cache>,
}
impl Storage {
    pub(super) fn new(file: File) -> Self {
        Self {
            file,
            bootstrap: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            cache: Mutex::default(),
        }
    }
    pub(super) fn len(&self) -> CoreResult<u64> {
        Ok(self.file.metadata()?.len())
    }
    pub(super) fn begin(&self) {
        self.bootstrap.store(true, Ordering::Release);
    }
    pub(super) fn active(&self) -> bool {
        self.bootstrap.load(Ordering::Acquire)
    }
    pub(super) fn finish(&self, end: u64) -> CoreResult<()> {
        let mut cache = self.cache.lock().map_err(|_| BAD)?;
        for (&offset, page) in &mut cache.pages {
            page.flush(&self.file, offset)?;
        }
        if cache.next != 0 {
            self.file.set_len(end)?;
        }
        *cache = Cache::default();
        self.bootstrap.store(false, Ordering::Release);
        Ok(())
    }
    pub(super) fn read_exact_at(&self, out: &mut [u8], offset: u64) -> CoreResult<()> {
        if !self.active() {
            return Ok(self.file.read_exact_at(out, offset)?);
        }
        self.cache.lock().map_err(|_| BAD)?.visit(
            &self.file,
            offset,
            out.len(),
            |page, at, done, n| {
                out[done..done + n].copy_from_slice(&page.bytes[at..at + n]);
            },
        )
    }
    /// Make every appended byte durable before SQL publishes a root to it.
    pub(super) fn sync(&self) -> CoreResult<()> {
        if self.dirty.swap(false, Ordering::AcqRel) {
            if let Err(e) = self.file.sync_data() {
                self.dirty.store(true, Ordering::Release);
                return Err(e.into());
            }
        }
        Ok(())
    }
    pub(super) fn write_all_at(&self, bytes: &[u8], offset: u64) -> CoreResult<()> {
        self.dirty.store(true, Ordering::Release);
        if !self.active() {
            return Ok(self.file.write_all_at(bytes, offset)?);
        }
        self.cache.lock().map_err(|_| BAD)?.visit(
            &self.file,
            offset,
            bytes.len(),
            |page, at, done, n| {
                page.bytes[at..at + n].copy_from_slice(&bytes[done..done + n]);
                page.dirty = true;
            },
        )
    }
}

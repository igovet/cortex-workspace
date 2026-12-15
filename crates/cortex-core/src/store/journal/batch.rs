//! Only a synchronous store write callback owns a batch. There is no await
//! or connection handoff between BEGIN and COMMIT. Uncommitted bytes never
//! enter the shared read cache.
use crate::{CoreError, CoreResult};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

struct Stream {
    file: File,
    start: u64,
    bytes: Vec<u8>,
}
impl Stream {
    fn flush(mut self) -> CoreResult<()> {
        self.file.write_all(&self.bytes)?;
        self.file.sync_data()?;
        Ok(())
    }
}
struct Frame {
    root: PathBuf,
    streams: HashMap<String, Stream>,
}
thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}
pub(in crate::store) struct Batch;
impl Batch {
    pub(in crate::store) fn start(root: PathBuf) -> Self {
        FRAMES.with_borrow_mut(|stack| {
            stack.push(Frame {
                root,
                streams: HashMap::new(),
            })
        });
        Self
    }
    pub(in crate::store) fn flush(&self) -> CoreResult<()> {
        let streams =
            FRAMES.with_borrow_mut(|stack| std::mem::take(&mut stack.last_mut().unwrap().streams));
        if streams.len() <= 1 {
            return streams.into_values().try_for_each(Stream::flush);
        }
        // Use the writer itself for one of the four independent flushes.
        let mut lanes: [Vec<Stream>; 4] = Default::default();
        for (i, s) in streams.into_values().enumerate() {
            lanes[i % 4].push(s);
        }
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            let [local, others @ ..] = lanes;
            for lane in others.into_iter().filter(|l| !l.is_empty()) {
                workers.push(
                    std::thread::Builder::new()
                        .name("history-flush".into())
                        .spawn_scoped(scope, move || {
                            lane.into_iter().try_for_each(Stream::flush)
                        })?,
                );
            }
            local.into_iter().try_for_each(Stream::flush)?;
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| CoreError::Refused("history_flush_failed"))??;
            }
            Ok(())
        })
    }
}
impl Drop for Batch {
    fn drop(&mut self) {
        FRAMES.with_borrow_mut(|stack| {
            stack.pop();
        });
    }
}

pub(super) fn append(
    root: &Path,
    stream: &str,
    line: Vec<u8>,
    transaction_only: bool,
) -> CoreResult<u64> {
    FRAMES.with_borrow_mut(|stack| {
        let Some(frame) = stack.last_mut().filter(|f| f.root == root) else {
            if transaction_only {
                return Err(CoreError::Refused("history_worker_file_busy"));
            }
            return super::files::append(root, stream, &line);
        };
        let s = match frame.streams.entry(stream.to_owned()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let (file, start) = if transaction_only {
                    super::files::reserve_transaction_stream(root, stream)?
                } else {
                    super::files::reserve(root, stream)?
                };
                e.insert(Stream {
                    file,
                    start,
                    bytes: line,
                });
                return Ok(start);
            }
        };
        let offset = s
            .start
            .checked_add(s.bytes.len() as u64)
            .ok_or(super::INVALID)?;
        s.bytes.extend_from_slice(&line);
        Ok(offset)
    })
}
pub(super) fn staged(root: &Path, stream: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    FRAMES.with_borrow(|stack| {
        let frame = stack.last().filter(|f| f.root == root)?;
        let s = frame.streams.get(stream)?;
        let pos = usize::try_from(offset.checked_sub(s.start)?).ok()?;
        Some(s.bytes.get(pos..pos.checked_add(len)?)?.to_vec())
    })
}

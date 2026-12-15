//! Split a display write into a read-only binding check, a durable file append
//! and a small index mutation. Only the first display operation for a task
//! can use the initial snapshot. Later rows may depend on its uncommitted seq.
use super::{CoreError, CoreResult, DeferredBody, Store};
use std::collections::HashSet;

pub type StreamPublish =
    Box<dyn FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static>;
pub type StreamAppend = Box<dyn FnOnce() -> CoreResult<StreamPublish> + Send + 'static>;
type Custom = Box<dyn FnOnce(&rusqlite::Connection) -> CoreResult<StreamAppend> + Send + 'static>;

pub(super) enum Prepare {
    Custom(Custom),
    Live(super::live::Input),
}
impl Prepare {
    fn bind(self, db: &rusqlite::Connection) -> CoreResult<StreamAppend> {
        match self {
            Self::Custom(job) => job(db),
            Self::Live(input) => input.single(db),
        }
    }
}

pub(super) struct Pending {
    pub history: Option<super::history::Job>,
    pub task: Option<String>,
    pub prepare: Option<Prepare>,
    pub body: DeferredBody,
}
impl Pending {
    pub fn plain(body: DeferredBody) -> Self {
        Self {
            history: None,
            task: None,
            prepare: None,
            body,
        }
    }
}

pub(super) struct Prepared {
    pub jobs: Vec<(bool, DeferredBody)>,
    pub durable: bool,
    _access: Option<crate::store::locks::AccessLock>,
}

pub(super) fn prepare(store: &Store, pending: Vec<Pending>) -> CoreResult<Prepared> {
    let mut batch = Prepared {
        jobs: Vec::with_capacity(pending.len()),
        durable: false,
        _access: None,
    };
    if !pending.iter().any(|p| p.prepare.is_some()) {
        batch
            .jobs
            .extend(pending.into_iter().map(|p| (false, p.body)));
        return Ok(batch);
    }
    // Exclude purge and relocation until the index transaction finishes.
    batch._access = store.access()?;
    let mut seen = HashSet::new();
    let mut barrier = false;
    let mut appends = Vec::new();
    store.read(|db| {
        for p in pending {
            let first = if let Some(task) = p.task {
                seen.insert(task)
            } else {
                barrier = true;
                false
            };
            if first && !barrier {
                if let Some(bind) = p.prepare {
                    match bind.bind(db) {
                        Ok(append) => appends.push((batch.jobs.len(), append)),
                        // A revoked or replaced binding gets no display entry,
                        // exactly like an unsuccessful deferred savepoint.
                        Err(CoreError::Refused(
                            "native_activity_binding_invalid" | "native_activity_binding_ambiguous",
                        )) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            batch.jobs.push((false, p.body));
        }
        Ok(())
    })?;
    batch.durable = !appends.is_empty();
    // Never hold a SQLite transaction (including a WAL snapshot) across sync.
    // Wait for every append even on failure before releasing the owner fence.
    while let Some((index, append)) = appends.pop() {
        std::thread::scope(|scope| -> CoreResult<()> {
            let mut workers = Vec::new();
            for _ in 0..3 {
                let Some((i, job)) = appends.pop() else { break };
                let handle = std::thread::Builder::new()
                    .name("history-stream".into())
                    .spawn_scoped(scope, job)?;
                workers.push((i, handle));
            }
            batch.jobs[index] = (true, append()?);
            for (i, handle) in workers {
                batch.jobs[i] = (
                    true,
                    handle
                        .join()
                        .map_err(|_| CoreError::Refused("history_stream_failed"))??,
                );
            }
            Ok(())
        })?;
    }
    Ok(batch)
}

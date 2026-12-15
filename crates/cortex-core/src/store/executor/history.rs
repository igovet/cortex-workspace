//! Task-local history publication. Jobs retain their existing display tickets.
//! The dispatcher alone assigns queues to connections and joins all outstanding
//! commits before returning to an ordered operation.
use super::{live, Deferred, Pending, ProjectKey, Store, StoreExecutor};
use crate::store::file_state::HistoryStore;
use crate::{CoreError, CoreResult};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, sync_channel, RecvTimeoutError, Sender, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
const LIMIT: usize = 4;
const CLOSED: CoreError = CoreError::Refused("storage_executor_closed");
type Single = Box<dyn FnOnce(&HistoryStore, &str, &AtomicBool) -> CoreResult<()> + Send>;
pub(super) enum Job {
    Acknowledged(Single),
    Display(tokio::sync::OwnedSemaphorePermit, super::DeferredBody),
}

impl Job {
    fn group(self, task: &str, queued: &mut VecDeque<Pending>) -> Single {
        let (permit, body) = match self {
            Self::Acknowledged(run) => return run,
            Self::Display(permit, body) => (permit, body),
        };
        // One display can write the primary session and its mirror. Never
        // absorb an acknowledged job, or cross it to reach a later update.
        let mut batch = vec![(permit, body)];
        while batch.len() < super::DISPLAY_SLICE {
            let Some(i) = queued
                .iter()
                .position(|row| row.task.as_deref() == Some(task))
            else {
                break;
            };
            if !matches!(queued[i].history, Some(Self::Display(..))) {
                break;
            }
            if let Some(Self::Display(permit, body)) = queued.remove(i).unwrap().history {
                batch.push((permit, body));
            }
        }
        Box::new(move |store, task, closing| {
            write(store, task, closing, None, |tx| {
                for (_permit, body) in batch {
                    let before = tx.total_changes();
                    match body(tx) {
                        Err(CoreError::Refused(
                            "native_activity_binding_invalid" | "native_activity_binding_ambiguous",
                        )) if tx.total_changes() == before => {}
                        result => result?,
                    }
                }
                Ok(())
            })
        })
    }
}
type Completion = (usize, String, CoreResult<()>);
struct Request {
    task: String,
    job: Single,
    done: Sender<Completion>,
}
struct Worker {
    sender: Option<SyncSender<Request>>,
    handle: Option<thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Worker {
    fn start(index: usize, key: ProjectKey, closing: Arc<AtomicBool>) -> CoreResult<Self> {
        let (sender, recv) = sync_channel::<Request>(1);
        let handle = thread::Builder::new()
            .name(format!("cortex-history-{index}"))
            .spawn(move || {
                crate::io_priority::raise_thread();
                let mut connection = None;
                loop {
                    let request = match recv.recv_timeout(Duration::from_secs(30)) {
                        Ok(req) => req,
                        Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {
                            connection = None;
                            continue;
                        }
                    };
                    let Request { task, job, done } = request;
                    let result = (|| {
                        if connection.is_none() {
                            // RuntimeValidate shares the active format-13 scratch
                            // projection. It never initializes or migrates a store.
                            connection = Some(HistoryStore::open(key.clone())?);
                        }
                        job(connection.as_ref().unwrap(), &task, &closing)
                    })();
                    let _ = done.send((index, task, result));
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
        })
    }
}

#[derive(Default)]
pub(super) struct Pool(Vec<Worker>);

impl Deferred {
    // At an ordered boundary preserve mixed display order. A history job may
    // only run via its restricted transaction, even during shutdown.
    pub(super) fn commit_rows(&self, store: &Store, rows: Vec<Pending>) -> CoreResult<()> {
        if !rows.iter().any(|row| row.history.is_some()) {
            return super::commit_deferred(store, rows);
        }
        let mut rows = VecDeque::from(rows);
        while let Some(first) = rows.front() {
            let history = first.history.is_some();
            let count = rows
                .iter()
                .take_while(|row| row.history.is_some() == history)
                .count();
            let batch = rows.drain(..count).collect();
            if history {
                self.commit_history(store, batch, None)?;
            } else {
                super::commit_deferred(store, batch)?;
            }
        }
        Ok(())
    }

    pub(super) fn commit_history(
        &self,
        store: &Store,
        rows: Vec<Pending>,
        mut live: Option<&mut live::Buffer>,
    ) -> CoreResult<()> {
        let mut pool = self.history.lock().map_err(|_| CLOSED)?;
        let mut queued = VecDeque::from(rows);
        // Keep accepting peers only while at least one original task is
        // outstanding. A stream of late arrivals cannot indefinitely defer
        // materializing owner commands or publishing completed live ranges.
        let mut original: HashSet<_> = queued.iter().filter_map(|row| row.task.clone()).collect();
        let mut running = HashSet::new();
        let mut free = (0..LIMIT).rev().collect::<Vec<_>>();
        let (done, finished) = channel();
        let mut failure = None;
        loop {
            while !free.is_empty() && failure.is_none() {
                let Some(i) = queued
                    .iter()
                    .position(|row| !running.contains(row.task.as_ref().unwrap()))
                else {
                    break;
                };
                let row = queued.remove(i).unwrap();
                let task = row.task.unwrap();
                if let Some(buffer) = live.as_deref_mut() {
                    buffer.invalidate(&task);
                }
                let index = free.pop().unwrap();
                if index == pool.0.len() {
                    match Worker::start(index, store.key().clone(), self.closing.clone()) {
                        Ok(worker) => pool.0.push(worker),
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    }
                }
                let request = Request {
                    task: task.clone(),
                    job: row.history.unwrap().group(&task, &mut queued),
                    done: done.clone(),
                };
                if pool.0[index]
                    .sender
                    .as_ref()
                    .unwrap()
                    .send(request)
                    .is_err()
                {
                    failure = Some(CLOSED);
                    break;
                }
                running.insert(task);
            }
            if running.is_empty() {
                return failure.map_or(Ok(()), Err);
            }
            match finished.recv_timeout(Duration::from_millis(5)) {
                Ok((index, task, result)) => {
                    running.remove(&task);
                    free.push(index);
                    if let Err(error) = result {
                        failure = Some(error);
                    } else if live.is_some()
                        && !queued.iter().any(|row| row.task.as_ref() == Some(&task))
                    {
                        original.remove(&task);
                        self.admission.history_settled(&task);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err(CLOSED),
                Err(RecvTimeoutError::Timeout) => {
                    if pool
                        .0
                        .iter()
                        .any(|worker| worker.handle.as_ref().unwrap().is_finished())
                    {
                        return Err(CLOSED);
                    }
                    // A second task can arrive after the first callback has
                    // blocked. Reserve it before removing its display ticket.
                    if let Some(buffer) = live.as_deref() {
                        if failure.is_none() && !free.is_empty() && !original.is_empty() {
                            let mut occupied = running.clone();
                            occupied.extend(queued.iter().filter_map(|row| row.task.clone()));
                            let extra =
                                self.admission
                                    .take_history(self, buffer, occupied, free.len());
                            queued.extend(extra);
                        }
                    }
                }
            }
        }
    }
}

fn write<T>(
    store: &HistoryStore,
    task: &str,
    closing: &AtomicBool,
    mut waiting_since: Option<Instant>,
    body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T>,
) -> CoreResult<T> {
    let mut body = Some(body);
    loop {
        let result = store.write_task_history(task, |tx| body.take().unwrap()(tx));
        if body.is_some() && matches!(&result, Err(error) if error.code() == "busy") {
            // Acknowledged jobs can report a pre-callback refusal. Retain
            // already queued display updates until shutdown starts its wait.
            if closing.load(Ordering::Acquire) {
                waiting_since.get_or_insert_with(Instant::now);
            }
            if waiting_since.is_some_and(|start| start.elapsed() >= super::QUEUE_WAIT) {
                return result;
            }
            thread::sleep(Duration::from_millis(5));
        } else {
            return result;
        }
    }
}

impl StoreExecutor {
    fn task_history_available(&self) -> bool {
        self.writer.workspace
            && self
                .readers
                .first()
                .and_then(|lane| lane.reader.as_ref())
                .is_some_and(|store| store.file_state.is_some())
    }

    /// Acknowledge only after this task's own history commit. The store
    /// rejects changes outside that task's history and its outbox.
    pub fn write_task_history<T: Send + 'static>(
        &self,
        task: &str,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        if !self.task_history_available() {
            return Err(CoreError::Refused("unsupported_storage"));
        }
        let permit = self
            .history_space
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoreError::Refused("busy"))?;
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.defer_history(
            task,
            Job::Acknowledged(Box::new(move |store, task, closing| {
                let _permit = permit;
                let mut prepared = false;
                let result = write(store, task, closing, Some(Instant::now()), |tx| {
                    let value = body(tx)?;
                    prepared = true;
                    Ok(value)
                });
                // A failed publication after capture may have reached disk.
                // Fence later sequence allocation until recovery on reopen.
                let status = match &result {
                    Err(error) if prepared => Err(CoreError::Refused(error.code())),
                    _ => Ok(()),
                };
                let _ = send.send(result);
                status
            })),
        )?;
        Ok(recv)
    }

    /// The producer has already staged this task's update. Invalidated
    /// bindings have no visible display row, as on the ordinary display path.
    pub async fn write_task_display_async(
        &self,
        task: &str,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        if !self.task_history_available() {
            return self.write_display_async(task, body).await;
        }
        let permit = self.acquire_history_permit().await?;
        self.writer
            .defer_history(task, Job::Display(permit, Box::new(body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::{journal::tests::Scratch, locks::AccessLock},
        StoreChannel,
    };

    #[test]
    fn history_receipt_busy_before_callback_keeps_writer_available() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_workspace(key.clone())?;
        let guard = AccessLock::acquire(
            &key.directory().join(".file-state.lock"),
            false,
            true,
            Duration::ZERO,
        )?;
        let receipt = executor.write_task_history("blocked", |_| -> CoreResult<()> {
            panic!("busy history callback ran")
        })?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        runtime.block_on(async {
            let error = tokio::time::timeout(Duration::from_secs(5), receipt)
                .await
                .expect("unbounded history lock wait")
                .unwrap()
                .unwrap_err();
            assert_eq!(error.code(), "busy");
            drop(guard);
            executor
                .write_task_history("released", |_| Ok(()))?
                .await
                .unwrap()
        })
    }
}

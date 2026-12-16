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
type UpdateRow = (String, i64, String, String);
type PrepareRows =
    Box<dyn FnOnce(&rusqlite::Connection, &[UpdateRow]) -> CoreResult<Vec<UpdateRow>> + Send>;
type FilePrepare =
    Box<dyn FnOnce(&FileDisplay<'_>, &[UpdateRow]) -> CoreResult<Vec<UpdateRow>> + Send>;
type Binding = (
    String,
    String,
    String,
    Option<String>,
    Vec<(String, i64, bool)>,
);
pub struct FileDisplay<'a>(
    pub(in crate::store) &'a crate::store::file_state::rows::display::DisplayReader,
);
impl FileDisplay<'_> {
    pub fn previous_message(&self,task:&str,channel:&str,session:&str,seq:i64)->CoreResult<Option<String>> {
        self.0.previous_message(task,channel,session,seq)
    }
    pub fn prior(
        &self,
        task: &str,
        attempt: &str,
        call: &str,
    ) -> CoreResult<Option<(String, i64, String, bool)>> {
        self.0.prior(task, attempt, call)
    }
    pub fn snapshot(&self, task: &str, channel: &str, engine_session: &str) -> CoreResult<Binding> {
        self.0.snapshot(task, channel, engine_session)
    }
}
pub(super) enum Job {
    File(tokio::sync::OwnedSemaphorePermit, bool, FilePrepare),
    Acknowledged(Single),
    Display(tokio::sync::OwnedSemaphorePermit, super::DeferredBody),
    Prepared(tokio::sync::OwnedSemaphorePermit, bool, PrepareRows),
}

impl Job {
    fn group(self, task: &str, queued: &mut VecDeque<Pending>) -> Single {
        let (permit, body) = match self {
            Self::Acknowledged(run) => return run,
            Self::File(permit, _, body) => {
                let mut batch = vec![(permit, body)];
                while batch.len() < super::DISPLAY_SLICE {
                    let Some(index) = queued
                        .iter()
                        .position(|row| row.task.as_deref() == Some(task))
                    else {
                        break;
                    };
                    if !matches!(queued[index].history, Some(Self::File(_, false, _))) {
                        break;
                    }
                    if let Some(Self::File(permit, _, body)) = queued.remove(index).unwrap().history
                    {
                        batch.push((permit, body));
                    }
                }
                return Box::new(move |store, task, closing| {
                    retry_before_prepare(closing, batch, |batch| {
                        store.write_file_rows(task, |db| {
                            let mut rows = Vec::new();
                            for (_permit, prepare) in batch.take().unwrap() {
                                match prepare(db, &rows) {
                                    Ok(more) => rows.extend(more),
                                    Err(CoreError::Refused(
                                        "native_activity_binding_invalid"
                                        | "native_activity_binding_ambiguous",
                                    )) => {}
                                    Err(error) => return Err(error),
                                }
                            }
                            Ok(rows)
                        })
                    })
                });
            }
            Self::Prepared(permit, _, body) => {
                let mut batch = vec![(permit, body)];
                while batch.len() < super::DISPLAY_SLICE {
                    let Some(index) = queued
                        .iter()
                        .position(|row| row.task.as_deref() == Some(task))
                    else {
                        break;
                    };
                    // A split result resolves its announcement from the committed
                    // journal. Finish preceding rows before computing that result.
                    if !matches!(queued[index].history, Some(Self::Prepared(_, false, _))) {
                        break;
                    }
                    if let Some(Self::Prepared(permit, _, body)) =
                        queued.remove(index).unwrap().history
                    {
                        batch.push((permit, body));
                    }
                }
                return Box::new(move |store, task, closing| {
                    retry_before_prepare(closing, batch, |batch| {
                        store.write_update_rows(task, |db| {
                            let mut rows = Vec::new();
                            for (_permit, prepare) in batch.take().unwrap() {
                                match prepare(db, &rows) {
                                    Ok(more) => rows.extend(more),
                                    Err(CoreError::Refused(
                                        "native_activity_binding_invalid"
                                        | "native_activity_binding_ambiguous",
                                    )) => {}
                                    Err(error) => return Err(error),
                                }
                            }
                            Ok(rows)
                        })
                    })
                });
            }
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
            write(store, task, closing, |tx| {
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
    body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T>,
) -> CoreResult<T> {
    retry_before_prepare(closing, body, |body| {
        store.write_task_history(task, |tx| body.take().unwrap()(tx))
    })
}

fn retry_before_prepare<T, P>(
    closing: &AtomicBool,
    prepared: P,
    mut attempt: impl FnMut(&mut Option<P>) -> CoreResult<T>,
) -> CoreResult<T> {
    let mut waiting_since = None;
    let mut body = Some(prepared);
    loop {
        let result = attempt(&mut body);
        if body.is_some() && matches!(&result, Err(error) if error.code() == "busy") {
            // The producer has not yet run. Retain admitted rows during
            // lock contention and bound only shutdown. Never repeat a body.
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
    pub fn task_history_available(&self) -> bool {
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
                let result = write(store, task, closing, |tx| {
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

    /// Publish already journaled tool rows. The producer receives previous
    /// rows in this group to allocate the next position without SQL inserts.
    pub async fn write_file_display_async(
        &self,
        task: &str,
        needs_prior: bool,
        body: impl FnOnce(&FileDisplay<'_>, &[UpdateRow]) -> CoreResult<Vec<UpdateRow>> + Send + 'static,
    ) -> CoreResult<u64> {
        if !self.task_history_available() {
            return Err(CoreError::Refused("unsupported_storage"));
        }
        let permit = self.acquire_history_permit().await?;
        self.writer
            .defer_history(task, Job::File(permit, needs_prior, Box::new(body)))
    }

    pub async fn write_prepared_display_async(
        &self,
        task: &str,
        needs_prior: bool,
        body: impl FnOnce(&rusqlite::Connection, &[UpdateRow]) -> CoreResult<Vec<UpdateRow>>
            + Send
            + 'static,
    ) -> CoreResult<u64> {
        if !self.task_history_available() {
            return self
                .write_display_async(task, move |tx| {
                    let rows = body(tx, &[])?;
                    let mut insert = tx.prepare("INSERT INTO host_updates VALUES (?,?,?,?)")?;
                    for row in rows {
                        insert.execute(row)?;
                    }
                    Ok(())
                })
                .await;
        }
        let permit = self.acquire_history_permit().await?;
        self.writer
            .defer_history(task, Job::Prepared(permit, needs_prior, Box::new(body)))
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

pub(super) fn live_ranges(
    task: String,
    ranges: Vec<(live::LiveTarget, String, String)>,
) -> Pending {
    Pending {
        task: Some(task),
        prepare: None,
        body: Box::new(|_| Err(CLOSED)),
        history: Some(Job::Acknowledged(Box::new(move |store, task, closing| {
            retry_before_prepare(closing, ranges, |ranges| {
                store.publish_live_ranges(task, || ranges.take().unwrap())
            })
        }))),
    }
}

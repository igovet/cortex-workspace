//! Bounded blocking SQLite lanes. Construct/drop on a service blocking thread;
//! awaiting returned oneshot receivers never runs SQLite on an async reactor.
use super::{OpenMode, ProjectKey, Store};
use crate::{
    error::refuse,
    ownership::{ProjectOwner, SchedulerOwner},
    CoreError, CoreResult,
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{sync_channel, RecvTimeoutError, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};
/// The store, or the refusal that stopped this job from running (a shared
/// writer that could not retake the scheduler lease).
type Job = Box<dyn FnOnce(CoreResult<&Store>) + Send + 'static>;
/// A caller's reply, given the outcome of the shared commit of its group.
type Reply = Box<dyn FnOnce(CoreResult<()>) + Send + 'static>;
/// One [`StoreExecutor::write`] body. Run inside a group transaction (or given the
/// refusal that stopped the group), it returns whether its changes stand and the reply
/// to send once the group's COMMIT outcome is known.
type TxJob =
    Box<dyn FnOnce(CoreResult<&rusqlite::Transaction<'_>>) -> (bool, Reply) + Send + 'static>;
/// What a writer job needs: the whole store (publication-style jobs that manage their own
/// transactions, run alone) or one transaction body (grouped with its neighbours).
enum Work {
    Draft(Job),
    Transcript(TranscriptTarget, Job),
    Store(Job),
    Tx(TxJob),
}

// Only these operations have a known transcript dependency before the job runs.
// Ordinary closures can change project-wide state or claim a request ID.
enum TranscriptTarget {
    Prompt(String),
    Task(String),
}

impl TranscriptTarget {
    fn resolve(&self, store: &Store) -> CoreResult<Option<String>> {
        match self {
            Self::Task(task) => Ok(Some(task.clone())),
            Self::Prompt(execution) => store.prompt_target(execution),
        }
    }
}
/// At most this many queued write bodies share one transaction and one fsync.
pub const GROUP_LIMIT: usize = 64;
/// A group stops taking queued bodies once it has run this long, so the transaction
/// (and the writer lock it holds) stays short.
pub const GROUP_BUDGET: Duration = Duration::from_millis(2);
/// How long an idle shared writer keeps the scheduler lease.
const IDLE_RELEASE: Duration = Duration::from_millis(1000);
/// How long opening a shared writer waits for another process's idle release.
const OPEN_WAIT: Duration = Duration::from_millis(5000);
const LEASE_RETRY: Duration = Duration::from_millis(50);
const QUEUE_LIMIT: usize = 128;
/// Extra slots on the same FIFO, never available to background producers.
const OWNER_QUEUE_LIMIT: usize = 8;
/// Ordinary waiters (such as the sprint scheduler) do not use the reserve.
const QUEUE_WAIT: Duration = Duration::from_secs(2);
type Fences = (SchedulerOwner, ProjectOwner);
fn fences(key: &ProjectKey) -> CoreResult<Fences> {
    let scheduler = SchedulerOwner::acquire(key)?;
    // A peer releasing both locks can briefly hold only the project lock: that is
    // the same "another owner is busy" state, retried like the scheduler lock.
    let project = ProjectOwner::acquire(key).map_err(|e| match e.code() {
        "busy" => CoreError::Refused("scheduler_owner_busy"),
        _ => e,
    })?;
    Ok((scheduler, project))
}
/// Take both fences, waiting up to `OPEN_WAIT` for another process's idle release.
fn fences_waiting(key: &ProjectKey) -> CoreResult<Fences> {
    let started = Instant::now();
    loop {
        match fences(key) {
            Err(e) if e.code() == "scheduler_owner_busy" && started.elapsed() < OPEN_WAIT => {
                std::thread::sleep(LEASE_RETRY)
            }
            other => return other,
        }
    }
}
/// True when no task is unfinished, so no scheduler state depends on the lease.
fn idle(store: &Store) -> bool {
    store.all_runtime_tasks_finished().unwrap_or(false)
}
// An independent draft does not read or settle existing sessions. Between
// committed batches it may proceed without waiting for their display tails.
const DISPLAY_SLICE: usize = 16;
struct Lane {
    reader: Option<Arc<Store>>,
    workspace: bool,
    sender: Option<SyncSender<Item>>,
    thread: Option<std::thread::JoinHandle<()>>,
    space: Arc<tokio::sync::Semaphore>,
    owner_space: Arc<tokio::sync::Semaphore>,
    /// The writer lane's deferred display writes; `None` on read lanes.
    deferred: Option<Arc<Deferred>>,
}
/// What a lane receives: an ordinary job with its submission ticket, or a nudge to
/// re-examine the deferred writes (a first deferral, or a full deferral batch).
enum Item {
    Job(u64, Instant, Work, tokio::sync::OwnedSemaphorePermit),
    Wake,
}
/// A display-only write committed later, together with others (see
/// [`StoreExecutor::write_deferred`]).
type DeferredBody = StreamPublish;
pub(in crate::store) mod admission;
mod history;
pub use history::FileDisplay;
mod live;
mod runnable;
mod streams;
pub use live::LiveTarget;
use streams::{Pending, Prepare};
pub use streams::{StreamAppend, StreamPublish};
/// How long a deferred write may wait for companions before it commits.
pub const DEFER_WINDOW: Duration = Duration::from_millis(40);
/// A batch this large commits at once.
pub const DEFER_LIMIT: usize = 64;
#[derive(Default)]
struct Deferred {
    state: std::sync::Mutex<DeferredState>,
    admission: Arc<admission::Gate>,
    closing: Arc<AtomicBool>,
    history: std::sync::Mutex<history::Pool>,
}
#[derive(Default)]
struct DeferredState {
    closed: bool,
    // Last ordinary job queued versus dispatched. Wake and display tickets
    // are not barriers. Owner admission may never pass a queued control.
    ordered: u64,
    dispatched: u64,
    // A task-local writer may take earlier display tickets while a later
    // control waits. Keep its exact boundary even with several queued jobs.
    ordered_tickets: VecDeque<u64>,
    /// One counter orders ordinary jobs and deferred writes alike.
    ticket: u64,
    pending: Vec<(u64, Instant, Pending)>,
    // Independent workspace streams. Each active task gets one turn per
    // pass; unrelated callers keep their original ticket barriers.
    displays: VecDeque<VecDeque<(u64, Instant, Pending)>>,
    last_deferred: Option<Instant>,
    wake_queued: bool,
    // Only the most recent pending display submission of each independent task.
    display_tail: std::collections::HashMap<String, u64>,
}
/// Mark a failed or stopped writer before dropping its receiver. Submissions
/// that do not send a wake still have to observe the lane's exit.
struct WriterExit<'a>(&'a Deferred);
impl Drop for WriterExit<'_> {
    fn drop(&mut self) {
        self.0.closing.store(true, Ordering::Release);
        let mut state = self.0.lock();
        state.closed = true;
        state.display_tail.clear();
        let pending = std::mem::take(&mut state.pending);
        let displays = std::mem::take(&mut state.displays);
        drop(state);
        drop((pending, displays));
        *self.0.history.lock().unwrap_or_else(|e| e.into_inner()) = history::Pool::default();
    }
}
impl DeferredState {
    fn len(&self) -> usize {
        self.pending.len() + self.displays.iter().map(VecDeque::len).sum::<usize>()
    }

    fn task_before(&self, ticket: u64) -> bool {
        self.displays.iter().any(|q| q[0].0 < ticket)
    }

    fn split_display(&mut self) {
        let entry = self.pending.pop().expect("new display ticket");
        if let Some(q) = self
            .displays
            .iter_mut()
            .find(|q| q[0].2.task == entry.2.task)
        {
            q.push_back(entry);
        } else {
            self.displays.push_back(VecDeque::from([entry]));
        }
    }

    // The writer has already consumed every ordered job before this ticket.
    // Leave later display rows and other sessions in their existing queues.
    fn take_prompt_rows(&mut self, task: &str, before: u64) -> Vec<Pending> {
        let Some(i) = self
            .displays
            .iter()
            .position(|q| q[0].2.task.as_deref() == Some(task))
        else {
            return Vec::new();
        };
        let queue = &mut self.displays[i];
        let count = queue
            .partition_point(|entry| entry.0 < before)
            .min(DISPLAY_SLICE);
        let rows = queue.drain(..count).map(|(_, _, job)| job).collect();
        if queue.is_empty() {
            self.displays.remove(i);
            self.display_tail.remove(task);
        }
        rows
    }

    fn take_displays(&mut self, before: u64) -> Vec<Pending> {
        self.take_matching(before, |_| Some(true))
    }

    fn take_matching(
        &mut self,
        before: u64,
        mut eligible: impl FnMut(&Pending) -> Option<bool>,
    ) -> Vec<Pending> {
        let mut jobs = Vec::new();
        let mut remaining = self.displays.len();
        let mut limit = DISPLAY_SLICE;
        while remaining != 0 && jobs.len() < limit {
            let front = &self.displays[0][0];
            let staged = matches!(front.2.history, Some(history::Job::Display(..) | history::Job::Prepared(..) | history::Job::File(..)));
            if jobs.len() >= DISPLAY_SLICE && !staged {
                break;
            }
            // None leaves the next task at the front for the next turn.
            let take = if front.0 < before {
                let Some(take) = eligible(&front.2) else {
                    break;
                };
                take
            } else {
                false
            };
            let mut queue = self.displays.pop_front().unwrap();
            if take {
                if jobs.is_empty() && staged {
                    // Across four task writers, permit up to sixteen prepared
                    // display updates each without enlarging ordinary batches.
                    limit = DEFER_LIMIT;
                }
                let (ticket, _, job) = queue.pop_front().unwrap();
                let task = job.task.as_ref().unwrap();
                if self.display_tail.get(task) == Some(&ticket) {
                    self.display_tail.remove(task);
                }
                jobs.push(job);
                remaining = self.displays.len() + usize::from(!queue.is_empty());
            } else {
                remaining -= 1;
            }
            if !queue.is_empty() {
                self.displays.push_back(queue);
            }
        }
        jobs
    }

    fn push(&mut self, now: Instant, body: DeferredBody) -> u64 {
        self.ticket += 1;
        let after_idle = self
            .last_deferred
            .is_none_or(|last| now.duration_since(last) >= DEFER_WINDOW);
        self.last_deferred = Some(now);
        let deadline = if after_idle { now } else { now + DEFER_WINDOW };
        self.pending
            .push((self.ticket, deadline, Pending::plain(body)));
        self.ticket
    }
}
impl Deferred {
    fn commit_task_displays(&self, store: &Store, bodies: Vec<Pending>) -> CoreResult<()> {
        let mut jobs = Some(bodies.into_iter().map(|job| (false, job.body)).collect());
        loop {
            let result = store.write_tracked_inner(true, true, |tx, deltas| {
                let jobs = jobs.take().expect("display bodies run once");
                Ok(((), run_deferred(store, deltas, tx, jobs)?))
            });
            // A rejected BEGIN leaves every display body intact. Keep this
            // task-scoped window open for independent owner admission while
            // the projection is locked. Errors after the body never retry.
            if jobs.is_none()
                || !matches!(&result, Err(CoreError::Refused("stream_index_busy")))
                || self.closing.load(Ordering::Acquire)
            {
                return result;
            }
            std::thread::sleep(DEFER_WINDOW);
        }
    }

    // The exclusive Workspace writer already owns the scheduler lease.
    // Keep the task reserved while waiting on its earlier display rows and
    // while publishing the acknowledged transcript entry. The admission
    // gate also checks queued controls and reserves every other live task.
    fn transcript(
        &self,
        store: &Store,
        live: &mut live::Buffer,
        task: String,
        ticket: u64,
        job: Job,
    ) -> CoreResult<()> {
        let mut touched = std::collections::HashSet::from([task.clone()]);
        live.include_tasks(&mut touched);
        self.admission.during(store, Some(touched), || {
            let mut prepare = || -> CoreResult<()> {
                live.publish_task(store, &task)?;
                loop {
                    let rows = self.lock().take_prompt_rows(&task, ticket);
                    if rows.is_empty() {
                        return Ok(());
                    }
                    self.commit_rows(store, rows)?;
                }
            };
            if let Err(error) = prepare() {
                job(Err(CoreError::Refused(error.code())));
                return Err(error);
            }
            job(Ok(store));
            Ok(())
        })
    }

    // Take one kind of work at a time. Already staged displays need no
    // append slot, but must follow their own task's last published range.
    // Leave the next eligible kind at the front for the following turn.
    fn take_independent(&self, before: Option<u64>, live: &live::Buffer) -> Vec<Pending> {
        let mut state = self.lock();
        let cutoff = before.unwrap_or(u64::MAX);
        let boundary = state.pending.first().map_or(cutoff, |p| p.0.min(cutoff));
        let mut selected = std::collections::HashMap::<String, String>::new();
        let mut displays = false;
        let mut history = None;
        state.take_matching(boundary, |job| {
            if !selected.is_empty() && selected.len() >= live.slots() {
                return None;
            }
            let task = job.task.as_ref()?;
            if job.prepare.is_none() && live.can_display(task) {
                if !selected.is_empty()
                    || *history.get_or_insert(job.history.is_some()) != job.history.is_some()
                {
                    return None;
                }
                displays = true;
                return Some(true);
            }
            let Some(Prepare::Live(input)) = &job.prepare else {
                return (live.active() || !selected.is_empty()).then_some(false);
            };
            if live.slots() == 0 || !live.available(task, &input.key) {
                return Some(false);
            }
            if displays {
                return None;
            }
            if let Some(key) = selected.get(task) {
                return Some(*key == input.key);
            }
            selected.insert(task.clone(), input.key.clone());
            Some(true)
        })
    }

    // A continuous stream of steering replies can keep recv_timeout
    // ready forever. Service one independent slice after each burst.
    // The last dispatched ticket is safe even if a later control is
    // already queued. Never join an outstanding append here.
    fn between_bursts(
        &self,
        store: &Store,
        live: &mut live::Buffer,
        parked: Option<&Item>,
    ) -> CoreResult<()> {
        if live.due() == Some(Duration::ZERO) {
            live.publish(store, false)?;
        }
        let mut before = self.lock().dispatched;
        if let Some(Item::Job(ticket, ..)) = parked {
            before = before.min(*ticket);
        }
        let jobs = self.take_independent(Some(before), live);
        if jobs.is_empty() {
            return Ok(());
        }
        let mut tasks = jobs.iter().filter_map(|job| job.task.clone()).collect();
        live.include_tasks(&mut tasks);
        self.admission.during(store, Some(tasks), || {
            live.drain_workspace(self, store, jobs)
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DeferredState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Deferred writes submitted before `ticket`, or all of them.
    fn take(&self, before: Option<u64>) -> Vec<Pending> {
        let mut state = self.lock();
        let cutoff = before.unwrap_or(u64::MAX);
        let boundary = state.pending.first().map_or(cutoff, |p| p.0.min(cutoff));
        let jobs = state.take_displays(boundary);
        if !jobs.is_empty() {
            return jobs;
        }
        let barrier = state.displays.iter().fold(cutoff, |t, q| t.min(q[0].0));
        let split = state.pending.partition_point(|(t, _, _)| *t < barrier);
        if split != 0 {
            let through = state.pending[split - 1].0;
            state.display_tail.retain(|_, t| *t > through);
        }
        state
            .pending
            .drain(..split)
            .map(|(_, _, body)| body)
            .collect()
    }
    /// Time until the oldest pending write is due, when there is one.
    fn due_in(&self) -> Option<Duration> {
        self.due_in_at(Instant::now())
    }
    fn due_in_at(&self, now: Instant) -> Option<Duration> {
        let state = self.lock();
        let deadline = state
            .pending
            .first()
            .map(|p| p.1)
            .into_iter()
            .chain(state.displays.iter().map(|q| q[0].1))
            .min()?;
        Some(if state.len() >= DEFER_LIMIT {
            Duration::ZERO
        } else {
            deadline.saturating_duration_since(now)
        })
    }
}

#[cfg(test)]
mod deferred_tests {
    use super::*;
    use crate::{store::journal::tests::Scratch, StoreChannel};

    #[test]
    fn consecutive_replies_service_peer_displays_before_the_next_ticket() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_workspace(key)?;
        let limit = Duration::from_secs(5);
        let (entered, started) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        // Hold the first reply until every later ticket is queued. The
        // writer cannot get an idle timeout between these replies.
        let first = executor.write_steering_reply("active".into(), move |_| {
            entered.send(()).unwrap();
            gate.recv_timeout(limit).unwrap();
            Ok(())
        })?;
        started.recv_timeout(limit).unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let display = |value| {
            let seen = seen.clone();
            executor.write_display("peer", move |_| {
                seen.fetch_add(value, Ordering::SeqCst);
                Ok(())
            })
        };
        display(1)?;
        let mut replies = Vec::new();
        for _ in 1..OWNER_QUEUE_LIMIT {
            replies.push(executor.write_steering_reply("active".into(), |_| Ok(()))?);
        }
        let observed = seen.clone();
        let next = executor.write_steering_reply("active".into(), move |_| {
            Ok(observed.load(Ordering::SeqCst))
        })?;
        let observed = seen.clone();
        let control = executor.write(move |_| Ok(observed.load(Ordering::SeqCst)))?;
        display(2)?;
        release.send(()).unwrap();
        first.blocking_recv().unwrap()?;
        for reply in replies {
            reply.blocking_recv().unwrap()?;
        }
        assert_eq!(next.blocking_recv().unwrap()?, 1);
        assert_eq!(control.blocking_recv().unwrap()?, 1);
        executor.write(|_| Ok(()))?.blocking_recv().unwrap()?;
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn history_permit_backpressure_releases_without_blocking_owner_lane() -> CoreResult<()> {
        use serde_json::json;
        use std::future::{poll_fn, Future};
        use tokio::{sync::oneshot, time::timeout};

        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let root = key.checkout_root().to_string_lossy().into_owned();
        let executor = Arc::new(StoreExecutor::open_workspace(key)?);
        executor
            .write(move |db| {
                db.execute(
                    "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                    [root],
                )?;
                Ok(())
            })?
            .blocking_recv()
            .unwrap()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        runtime.block_on(async {
            let limit = Duration::from_secs(5);
            let capacity = executor.history_space.available_permits();
            assert!(capacity > 1);
            let mut held = Vec::with_capacity(capacity - 1);
            for _ in 1..capacity {
                held.push(executor.acquire_history_permit().await?);
            }
            // The final permit belongs to a real display write until its body exits.
            let (entered, running) = oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            executor
                .write_display_async("busy", move |tx| {
                    assert!(!tx.is_autocommit());
                    entered.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(15))
                        .map_err(|_| CoreError::Refused("display_gate_closed"))
                })
                .await?;
            timeout(limit, running).await.unwrap().unwrap();
            assert_eq!(executor.history_space.available_permits(), 0);

            let (waiting, parked) = oneshot::channel();
            let (published, completed) = oneshot::channel();
            let producer = executor.clone();
            let waiter = tokio::spawn(async move {
                let mut waiting = Some(waiting);
                let mut write = std::pin::pin!(producer.write_display_async("next", move |_| {
                    published.send(()).unwrap();
                    Ok(())
                }));
                poll_fn(|cx| {
                    let result = write.as_mut().poll(cx);
                    if result.is_pending() {
                        if let Some(ready) = waiting.take() {
                            ready.send(()).unwrap();
                        }
                    }
                    result
                })
                .await
            });
            timeout(limit, parked).await.unwrap().unwrap();
            let command = json!({"protocol":{"major":1,"minor":17},"requestId":"saturated",
                "projectId":"p","actorId":"owner","operation":"tasks.create","target":"p",
                "expectedVersion":"0","ownerEpoch":null,
                "payload":{"description":"Owner draft","checkout":{"kind":"main"}}});
            let receipt = timeout(
                limit,
                executor.create_owner_draft("p".into(), "owner".into(), command),
            )
            .await
            .expect("draft blocked on saturated history")?;
            assert_eq!(receipt["outcome"], "recorded");
            assert!(!waiter.is_finished());
            assert_eq!(executor.history_space.available_permits(), 0);

            // No held permit is released here. Only the running body's exit
            // can wake the producer that was already parked on the executor.
            release.send(()).unwrap();
            timeout(limit, waiter).await.unwrap().unwrap()?;
            timeout(limit, completed).await.unwrap().unwrap();
            let task = receipt["target"].as_str().unwrap().to_owned();
            executor
                .publication_wait(move |store| {
                    store.read(|db| {
                        let description: String = db.query_row(
                            "SELECT description FROM workspace_tasks WHERE task_id=?",
                            [task],
                            |r| r.get(0),
                        )?;
                        assert_eq!(description, "Owner draft");
                        Ok(())
                    })
                })
                .await?;
            assert_eq!(executor.history_space.available_permits(), 1);
            drop(held);
            assert_eq!(executor.history_space.available_permits(), capacity);
            Ok(())
        })
    }

    #[test]
    fn prompt_flush_keeps_other_tasks_and_later_tickets_pending() {
        let mut state = DeferredState::default();
        for task in ["busy", "current", "busy", "current"] {
            state.push(Instant::now(), Box::new(|_| Ok(())));
            state.pending.last_mut().unwrap().2.task = Some(task.into());
            state.split_display();
        }
        assert_eq!(state.take_prompt_rows("current", 4).len(), 1);
        assert!(state.take_prompt_rows("current", 4).is_empty());
        assert_eq!(state.take_displays(4).len(), 2);
        assert_eq!(state.take_prompt_rows("current", 5).len(), 1);
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn live_append_slots_rotate_across_more_tasks_than_workers() {
        let deferred = Deferred::default();
        let live = live::Buffer::default();
        let mut state = deferred.lock();
        for task in 0..=live.slots() {
            for _ in 0..2 {
                state.push(Instant::now(), Box::new(|_| unreachable!()));
                let job = &mut state.pending.last_mut().unwrap().2;
                job.task = Some(task.to_string());
                job.prepare = Some(Prepare::Live(live::Input {
                    key: "message".into(),
                    text: Box::new(String::new),
                    file_bind: None,
                    bind: Box::new(|_| unreachable!()),
                }));
                state.split_display();
            }
        }
        drop(state);
        assert_eq!(deferred.take_independent(None, &live).len(), live.slots());
        let second = deferred.take_independent(None, &live);
        assert_eq!(second[0].task, Some(live.slots().to_string()));
    }

    #[test]
    fn displays_rotate_before_ordered_barriers() {
        let deferred = Deferred::default();
        let mut state = deferred.lock();
        let now = Instant::now();
        for task in
            std::iter::repeat_n("busy", DISPLAY_SLICE + 1).chain(["peer", "other", "", "later"])
        {
            state.push(now, Box::new(|_| Ok(())));
            if !task.is_empty() {
                state.pending.last_mut().unwrap().2.task = Some(task.into());
                state.split_display();
            }
        }
        drop(state);
        let take = || {
            deferred
                .take(None)
                .into_iter()
                .map(|job| job.task.unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let first = take();
        assert_eq!(first.len(), DISPLAY_SLICE);
        assert_eq!(&first[..3], ["busy", "peer", "other"]);
        assert_eq!(take(), ["busy", "busy", "busy"]);
        assert_eq!(take(), [""]);
        assert_eq!(take(), ["later"]);
    }

    #[test]
    fn idle_leads_immediately_and_active_batches_keep_the_oldest_deadline() {
        let deferred = Deferred::default();
        let first = Instant::now();
        let second = first + Duration::from_millis(1);
        let third = second + Duration::from_millis(1);
        let idle = third + DEFER_WINDOW;

        deferred.lock().push(first, Box::new(|_| Ok(())));
        assert_eq!(deferred.due_in_at(first), Some(Duration::ZERO));
        assert_eq!(deferred.take(None).len(), 1);

        let before = deferred.lock().push(second, Box::new(|_| Ok(())));
        deferred.lock().push(third, Box::new(|_| Ok(())));
        assert_eq!(deferred.take(Some(before)).len(), 0);
        assert_eq!(
            deferred.due_in_at(second + DEFER_WINDOW),
            Some(Duration::ZERO)
        );
        assert_eq!(deferred.take(None).len(), 2);

        deferred.lock().push(idle, Box::new(|_| Ok(())));
        assert_eq!(deferred.due_in_at(idle), Some(Duration::ZERO));
        let fourth = idle + Duration::from_millis(1);
        let remaining = deferred.lock().push(fourth, Box::new(|_| Ok(())));
        assert_eq!(deferred.take(Some(remaining)).len(), 1);
        assert_eq!(
            deferred.due_in_at(fourth + DEFER_WINDOW),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn shared_writer_preserves_deferred_display_across_lease_contention() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_shared(key.clone())?;
        let competing_lease = fences_waiting(&key)?;
        executor.write_display("fixture-task", |db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('fixture','/fixture','owner','now',1)",
                [],
            )?;
            Ok(())
        })?;
        let refused = executor
            .publication(|_| -> CoreResult<()> { panic!("competing owner holds the lease") })?
            .blocking_recv()
            .expect("reply from writer during lease contention")
            .unwrap_err();
        assert_eq!(refused.code(), "scheduler_owner_busy");
        assert_eq!(executor.writer.deferred.as_ref().unwrap().lock().len(), 1);
        drop(competing_lease);

        let published: i64 = executor
            .publication(|store| {
                store.read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM workspace_projects WHERE project_id='fixture'",
                        [],
                        |row| row.get(0),
                    )?)
                })
            })?
            .blocking_recv()
            .expect("writer resumes after lease contention")?;
        assert_eq!(published, 1);
        Ok(())
    }

    #[test]
    fn failed_writer_rejects_later_deferred_submissions() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let mut executor = StoreExecutor::open(key)?;
        let (entered, entered_rx) = sync_channel(1);
        let (release, release_rx) = sync_channel(1);
        executor.write_stream(
            "first-task",
            move |_| {
                Ok(Box::new(move || {
                    entered.send(()).expect("append start observed");
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("append failure released");
                    refuse("fixture_append_failed")
                }))
            },
            |_| panic!("stream must attempt its append"),
        )?;
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer entered the append");
        executor.write_display("other-task", |_| panic!("writer has failed"))?;
        release.send(()).expect("allow append to fail");
        executor
            .writer
            .thread
            .take()
            .unwrap()
            .join()
            .expect("writer exited after append failure");
        assert_eq!(executor.writer.deferred.as_ref().unwrap().lock().len(), 0);
        assert_eq!(
            executor
                .write_display("other-task", |_| Ok(()))
                .unwrap_err()
                .code(),
            "storage_executor_closed"
        );
        assert_eq!(
            executor.write_deferred(|_| Ok(())).unwrap_err().code(),
            "storage_executor_closed"
        );
        Ok(())
    }

    #[test]
    fn display_batch_reports_store_failure_without_changing_generic_deferral() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        drop(Store::open(key.clone(), OpenMode::Initialize)?);
        let store = Store::open(key, OpenMode::LiveReadOnly)?;
        let write = || Pending::plain(Box::new(|_| panic!("store must refuse before the body")));
        commit_deferred(&store, vec![write()])?;
        let display = Pending {
            task: Some("fixture-task".into()),
            ..write()
        };
        assert_eq!(
            commit_deferred(&store, vec![display]).unwrap_err().code(),
            "inspection_read_only"
        );
        Ok(())
    }
}
/// Close the savepoint around one body: keep its changes, or roll back only them. An
/// error means the shared transaction itself is gone (SQLite rolled it back).
fn end_savepoint(tx: &rusqlite::Transaction<'_>, kept: bool) -> CoreResult<()> {
    Ok(tx.execute_batch(if kept {
        "RELEASE cortex_group"
    } else {
        "ROLLBACK TO cortex_group; RELEASE cortex_group"
    })?)
}
/// Run deferred display writes inside the current transaction, each in its own savepoint.
fn run_deferred(
    store: &Store,
    deltas: &mut super::file_state::Deltas,
    tx: &rusqlite::Transaction<'_>,
    bodies: Vec<(bool, DeferredBody)>,
) -> CoreResult<bool> {
    let mut changed = false;
    for (durable, body) in bodies {
        if changed {
            deltas.capture(store, tx)?;
        }
        tx.execute_batch("SAVEPOINT cortex_group")?;
        let before = tx.total_changes();
        let kept = match body(tx) {
            Ok(()) => true,
            Err(error) if durable => return Err(error),
            Err(_) => false,
        };
        end_savepoint(tx, kept)?;
        changed |= kept && tx.total_changes() != before;
    }
    Ok(changed)
}
/// One transaction for a batch of deferred writes alone. Each runs inside its own
/// savepoint. Failure to publish a durable stream stops the lane for recovery.
fn commit_deferred(store: &Store, bodies: Vec<Pending>) -> CoreResult<()> {
    if bodies.iter().any(|row| row.history.is_some()) {
        return refuse("invalid_history_dispatch");
    }
    // A non-replayable display row must survive a power loss before a later
    // stream can depend on its sequence number.
    let display = bodies.iter().any(|p| p.task.is_some());
    let batch = streams::prepare(store, bodies)?;
    let full = display && batch.jobs.iter().any(|(stream, _)| !stream);
    let result = store.write_tracked_inner(full, false, |tx, deltas| {
        Ok(((), run_deferred(store, deltas, tx, batch.jobs)?))
    });
    if display || batch.durable {
        result
    } else {
        Ok(())
    }
}
/// Group commit: `first` and the write bodies queued right behind it (at most
/// [`GROUP_LIMIT`], for at most [`GROUP_BUDGET`]) run in ONE `BEGIN IMMEDIATE` … `COMMIT`
/// with `synchronous=FULL`, each inside its own savepoint, so a failing body is rolled
/// back alone. Deferred writes submitted before a body run before it, in the same
/// transaction. Every reply is sent only after the shared COMMIT, in submission order:
/// a caller never sees success for a write that is not durable. A queued item that is
/// not a write body (a publication-style job or a wake) ends the group and is returned.
fn group(
    store: &Store,
    recv: &std::sync::mpsc::Receiver<Item>,
    deferred: Option<&Arc<Deferred>>,
    ticket: u64,
    first: TxJob,
) -> CoreResult<Option<Item>> {
    let pending = deferred.map(|d| d.take(Some(ticket))).unwrap_or_default();
    let mut batch = match streams::prepare(store, pending) {
        Ok(batch) => batch,
        Err(e) => {
            first(Err(CoreError::Refused(e.code()))).1(Ok(()));
            return Err(e);
        }
    };
    let started = Instant::now();
    let mut first = Some((ticket, first));
    let mut next = None;
    let mut replies: Vec<Reply> = Vec::new();
    let committed = store.write_tracked_inner(true, false, |tx, deltas| {
        let mut changed = false;
        loop {
            let (ticket, job) = match first.take() {
                Some(job) => job,
                None => {
                    if store.file_state.is_some()
                        || replies.len() >= GROUP_LIMIT
                        || started.elapsed() >= GROUP_BUDGET
                    {
                        break;
                    }
                    match recv.try_recv() {
                        Ok(Item::Job(ticket, submitted, Work::Tx(job), slot)) => {
                            // A stream needs a fresh snapshot after this group commits.
                            if deferred.is_some_and(|d| {
                                let state = d.lock();
                                state.task_before(ticket)
                                    || state
                                        .pending
                                        .iter()
                                        .take_while(|(t, _, _)| *t < ticket)
                                        .any(|(_, _, p)| p.prepare.is_some())
                            }) {
                                next = Some(Item::Job(ticket, submitted, Work::Tx(job), slot));
                                break;
                            }
                            drop(slot);
                            super::telemetry::queue_wait(false, submitted.elapsed());
                            (ticket, job)
                        }
                        Ok(other) => {
                            next = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            };
            // Never reorder: what was deferred before this body commits first.
            if let Some(deferred) = deferred {
                let mut jobs = std::mem::take(&mut batch.jobs);
                jobs.extend(
                    deferred
                        .take(Some(ticket))
                        .into_iter()
                        .map(|p| (false, p.body)),
                );
                match run_deferred(store, deltas, tx, jobs).and_then(|changed| {
                    if changed {
                        deltas.capture(store, tx)?;
                    }
                    Ok(changed)
                }) {
                    Ok(deferred_changed) => changed |= deferred_changed,
                    Err(error) => {
                        replies.push(job(Err(CoreError::Refused(error.code()))).1);
                        return Err(error);
                    }
                }
            }
            if let Err(error) = tx.execute_batch("SAVEPOINT cortex_group") {
                let error = CoreError::from(error);
                replies.push(job(Err(CoreError::Refused(error.code()))).1);
                return Err(error);
            }
            let before = tx.total_changes();
            let (kept, reply) = job(Ok(tx));
            replies.push(reply);
            end_savepoint(tx, kept)?;
            changed |= kept && tx.total_changes() != before;
        }
        Ok(((), changed))
    });
    let failed = batch.durable && committed.is_err();
    match committed {
        // The transaction never began: only the first body was taken, and it never ran.
        Err(error) if replies.is_empty() => {
            if let Some((_, job)) = first {
                job(Err(error)).1(Ok(()));
            }
        }
        Err(error) => {
            // Nothing in the group committed. A body that failed on its own keeps its error.
            for reply in replies {
                reply(Err(CoreError::Refused(error.code())));
            }
        }
        Ok(()) => {
            for reply in replies {
                reply(Ok(()));
            }
        }
    }
    if failed {
        return refuse("history_recovery_required");
    }
    Ok(next)
}
impl Lane {
    fn start(
        key: ProjectKey,
        mode: OpenMode,
        owner: bool,
        shared: bool,
        activate_files: bool,
        orphaned: Arc<AtomicBool>,
        name: &str,
    ) -> CoreResult<Self> {
        // A coalesced Wake occupies at most one slot, separate from both quotas.
        let reserve = if owner { OWNER_QUEUE_LIMIT } else { 0 };
        let (send, recv) = sync_channel::<Item>(QUEUE_LIMIT + reserve + usize::from(owner));
        let (ready, wait) = sync_channel(1);
        let deferred = owner.then(|| Arc::new(Deferred::default()));
        let pending = deferred.clone();
        let workspace = owner && activate_files && !shared;
        let space = Arc::new(tokio::sync::Semaphore::new(QUEUE_LIMIT));
        let owner_space = Arc::new(tokio::sync::Semaphore::new(reserve));
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // Store connections are the runtime's own bookkeeping, never a task process:
                // they read and commit at the session's default disk priority, not the
                // lowest level the service unit gives the work it starts (`io_priority`).
                crate::io_priority::raise_thread();
                let setup = || -> CoreResult<_> {
                    // Acquire the owner fence BEFORE any writable initialization.
                    let lease = if owner {
                        super::locks::private_directory(&key.anchor_directory(), true)?;
                        // A shared writer waits for another process's idle release;
                        // an exclusive one refuses at once.
                        Some(if shared {
                            fences_waiting(&key)?
                        } else {
                            fences(&key)?
                        })
                    } else {
                        None
                    };
                    // A read lane queues behind an exclusive migration instead of refusing `busy`.
                    let store = if owner {
                        let store = if activate_files {
                            Store::open_checked(
                                key.clone(),
                                mode,
                                QUEUE_WAIT,
                                Duration::from_secs(15),
                                None,
                                true,
                            )?
                            .ok_or(CoreError::Refused("unsupported_storage"))?
                        } else {
                            Store::open(key.clone(), mode)?
                        };
                        super::journal::stream::recover(&store)?;
                        if workspace {
                            super::owner_commands::initialize(&store)?;
                            pending.as_ref().unwrap().admission.install(&store)?;
                        }
                        store
                    } else {
                        // One writer: a reader connection never commits domain data.
                        Store::open_waiting(key.clone(), mode)?.read_lane()
                    };
                    Ok((store, lease))
                };
                match setup() {
                    Ok((store, mut lease)) => {
                        let _writer_exit = pending.as_deref().map(WriterExit);
                        let store = Arc::new(store);
                        let reader =
                            (!owner && mode == OpenMode::LiveReadOnly).then(|| store.clone());
                        if ready.send(Ok(reader)).is_err() {
                            return;
                        }
                        let retake = |lease: &mut Option<Fences>, wait| -> CoreResult<()> {
                            if shared && owner && lease.is_none() {
                                // A live process never releases the lease with an
                                // unfinished task, so an unfinished task found here was
                                // left by a process that is gone. Keep the lease and ask
                                // the runtime to recover it (never two schedulers).
                                let taken = if wait {
                                    fences_waiting(&key)
                                } else {
                                    fences(&key)
                                }?;
                                super::journal::stream::recover(&store)?;
                                if !idle(&store) {
                                    orphaned.store(true, Ordering::SeqCst);
                                }
                                *lease = Some(taken)
                            }
                            Ok(())
                        };
                        let mut bypasses = 0;
                        let mut carried = runnable::Queue::default();
                        let mut live = live::Buffer::default();
                        if workspace { live.pool = Arc::downgrade(pending.as_ref().unwrap()); }
                        let mut retry_lease_at: Option<Instant> = None;
                        let display_wait = |retry: Option<Instant>| {
                            let due = pending.as_ref()?.due_in()?;
                            Some(retry.map_or(due, |at| {
                                due.max(at.saturating_duration_since(Instant::now()))
                            }))
                        };
                        // Deferred writes submitted before `before` (all when `None`)
                        // commit first, in bounded display batches under the acquired lease.
                        let flush = |before: Option<u64>| -> CoreResult<()> {
                            let Some(deferred) = &pending else {
                                return Ok(());
                            };
                            loop {
                                let bodies = deferred.take(before);
                                if bodies.is_empty() {
                                    break;
                                }
                                deferred.commit_rows(&store, bodies)?;
                            }
                            Ok(())
                        };
                        'writer: loop {
                            if workspace && bypasses >= OWNER_QUEUE_LIMIT {
                                bypasses = 0;
                                if pending.as_ref().unwrap().between_bursts(&store, &mut live, carried.items.front()).is_err() {
                                    break;
                                }
                            }
                            // A job admitted after recv_timeout starts must not be
                            // overtaken by a later stream when the timeout fires.
                            let cutoff = pending.as_ref().map(|d| d.lock().ticket + 1);
                            let due = display_wait(retry_lease_at)
                                .into_iter()
                                .chain(live.due())
                                .min();
                            let wait = match (due, shared) {
                                (Some(due), true) => Some(due.min(IDLE_RELEASE)),
                                (Some(due), false) => Some(due),
                                (None, true) => Some(IDLE_RELEASE),
                                (None, false) => None,
                            };
                            let received = match (carried.items.pop_front(), wait) {
                                (Some(item), _) => Ok(item),
                                (None, Some(wait)) => recv.recv_timeout(wait),
                                (None, None) => {
                                    recv.recv().map_err(|_| RecvTimeoutError::Disconnected)
                                }
                            };
                            let received = match received {
                                Ok(item) if workspace => match carried.select(item, &recv, pending.as_ref().unwrap(), &store, &mut live) {
                                    Ok(item) => Ok(item),
                                    Err(_) => break,
                                },
                                other => other,
                            };
                            let (ticket, work) = match received {
                                Ok(Item::Job(ticket, submitted, work, slot)) => {
                                    if workspace {
                                        carried.dispatched(pending.as_ref().unwrap(), ticket);
                                    }
                                    drop(slot);
                                    super::telemetry::queue_wait(!owner, submitted.elapsed());
                                    (ticket, work)
                                }
                                Ok(Item::Wake) => {
                                    if let Some(deferred) = &pending {
                                        deferred.lock().wake_queued = false;
                                    }
                                    continue;
                                }
                                Err(RecvTimeoutError::Timeout) => {
                                    bypasses = 0;
                                    if due.is_some() {
                                        if display_wait(retry_lease_at) == Some(Duration::ZERO) {
                                            match retake(&mut lease, false) {
                                                Ok(()) => retry_lease_at = None,
                                                Err(error)
                                                    if error.code() == "scheduler_owner_busy" =>
                                                {
                                                    retry_lease_at =
                                                        Some(Instant::now() + LEASE_RETRY);
                                                    continue;
                                                }
                                                Err(_) => break,
                                            }
                                            let deferred = pending.as_ref().unwrap();
                                            let mut jobs = if workspace {
                                                deferred.take_independent(cutoff, &live)
                                            } else {
                                                Vec::new()
                                            };
                                            let independent = !jobs.is_empty();
                                            if !independent {
                                                if live.active() {
                                                    // Avoid spinning on a blocked queue's
                                                    // already elapsed deadline.
                                                    retry_lease_at = Some(Instant::now() + live::APPEND_POLL);
                                                } else {
                                                    jobs = deferred.take(cutoff);
                                                }
                                            }
                                            if !jobs.is_empty() {
                                                let mut tasks = jobs.iter().map(|p| p.task.clone())
                                                    .collect::<Option<std::collections::HashSet<_>>>();
                                                if let Some(keys) = tasks.as_mut() {
                                                    live.include_tasks(keys);
                                                }
                                                let result = if workspace && tasks.is_some() {
                                                    pending.as_ref().unwrap().admission.during(
                                                        &store, tasks, || {
                                                            if independent && jobs.iter().all(|row| row.history.is_some()) {
                                                                deferred.commit_history(&store, jobs, Some(&mut live))
                                                            } else if independent {
                                                                live.drain_workspace(deferred, &store, jobs)
                                                            } else if jobs.iter().any(|row| row.history.is_some()) {
                                                                live.publish(&store, true)?;
                                                                deferred.commit_rows(&store, jobs)
                                                            } else {
                                                                live.drain(&store, jobs)
                                                            }
                                                        },
                                                    )
                                                } else {
                                                    live.drain(&store, jobs)
                                                };
                                                if result.is_err() {
                                                    break 'writer;
                                                }
                                            }
                                        }
                                        if live.due() == Some(Duration::ZERO)
                                            && live.publish(&store, false).is_err()
                                        {
                                            break;
                                        }
                                        continue;
                                    }
                                    // Release only with every task finished: the
                                    // next job retakes the fences or is refused.
                                    if lease.is_some() && idle(&store) {
                                        lease = None;
                                    }
                                    continue;
                                }
                                Err(RecvTimeoutError::Disconnected) => {
                                    // Shutdown commits every write still deferred.
                                    if live.publish(&store, true).is_ok()
                                        && pending.as_ref().is_some_and(|d| d.lock().len() != 0)
                                        && retake(&mut lease, true).is_ok()
                                    {
                                        let _ = flush(None);
                                    }
                                    break;
                                }
                            };
                            // Drafts share the same admission FIFO and request-id
                            // namespace as starts. Only independent display work can
                            // be passed. Limit consecutive bypasses under a draft flood.
                            let work = match work {
                                Work::Draft(job)
                                    if bypasses < OWNER_QUEUE_LIMIT
                                        && pending.as_ref().is_some_and(|d| {
                                            d.lock().pending.first().is_none_or(|p| p.0 >= ticket)
                                        }) =>
                                {
                                    bypasses += 1;
                                    let d = pending.as_ref().unwrap();
                                    if d.admission.ordered_draft(&store, &d.closing, job).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                other => other,
                            };
                            let work = match work {
                                Work::Transcript(target, job) if workspace => {
                                    let d = pending.as_ref().unwrap();
                                    let prompt = matches!(target, TranscriptTarget::Prompt(_));
                                    let eligible = {
                                        let state = d.lock();
                                        (!prompt || live.due().is_some() || state.task_before(ticket))
                                            && state.pending.first().is_none_or(|p| p.0 >= ticket)
                                    };
                                    if eligible {
                                        match target.resolve(&store) {
                                            Ok(Some(task)) => {
                                                bypasses += 1;
                                                if d.transcript(&store, &mut live, task, ticket, job).is_err() {
                                                    break;
                                                }
                                                continue;
                                            }
                                            Ok(None) => {}
                                            Err(error) => {
                                                job(Err(error));
                                                break;
                                            }
                                        }
                                    }
                                    Work::Store(job)
                                }
                                other => other,
                            };
                            bypasses = 0;
                            if let Err(error) = live.publish(&store, true) {
                                match work {
                                    Work::Store(job) | Work::Draft(job) | Work::Transcript(_,job) => job(Err(error)),
                                    Work::Tx(job) => job(Err(error)).1(Ok(())),
                                }
                                break;
                            }
                            let ordered_draft = workspace && matches!(work, Work::Draft(_));
                            match work {
                                Work::Store(job) | Work::Draft(job) | Work::Transcript(_,job) => {
                                    if let Err(error) = retake(&mut lease, true) {
                                        let retryable = error.code() == "scheduler_owner_busy";
                                        job(Err(error));
                                        if retryable {
                                            continue;
                                        }
                                        break;
                                    }
                                    if let Err(error) = flush(Some(ticket)) {
                                        job(Err(error));
                                        break;
                                    }
                                    // A Store job may read, or commit several transactions
                                    // before an error. Signal from its actual Store writes.
                                    if ordered_draft {
                                        let d = pending.as_ref().unwrap();
                                        if d.admission.ordered_draft(&store, &d.closing, job).is_err() {
                                            break;
                                        }
                                    } else {
                                        job(Ok(&store));
                                    }
                                }
                                Work::Tx(job) => match retake(&mut lease, true) {
                                    Err(e) => job(Err(e)).1(Ok(())),
                                    Ok(()) => {
                                        if activate_files
                                            && pending
                                                .as_ref()
                                                .is_some_and(|d| d.lock().task_before(ticket))
                                        {
                                            if let Err(error) = flush(Some(ticket)) {
                                                job(Err(error)).1(Ok(()));
                                                break;
                                            }
                                        }
                                        let run = || group(&store, &recv, pending.as_ref(), ticket, job);
                                        let result = if workspace {
                                            pending.as_ref().unwrap().admission.during(&store, None, run)
                                        } else {
                                            run()
                                        };
                                        match result {
                                            Ok(next) => carried.items.extend(next),
                                            // A complete line may be ahead of the index. Do not
                                            // reuse its sequence before replay on reopen.
                                            Err(_) => break,
                                        }
                                    }
                                },
                            }
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        match wait.recv() {
            Ok(Ok(reader)) => Ok(Self {
                reader,
                workspace,
                sender: Some(send),
                thread: Some(thread),
                space,
                owner_space,
                deferred,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                refuse("storage_executor_unavailable")
            }
        }
    }
    fn submit(&self, job: Work, owner: bool) -> CoreResult<()> {
        let space = if owner {
            &self.owner_space
        } else {
            &self.space
        };
        let slot = space
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoreError::Refused(if owner { "owner_queue_busy" } else { "busy" }))?;
        self.enqueue(job, slot)
    }

    /// Only admitted jobs get tickets. Both classes retain the same FIFO.
    fn enqueue(&self, job: Work, slot: tokio::sync::OwnedSemaphorePermit) -> CoreResult<()> {
        let sender = self
            .sender
            .as_ref()
            .ok_or(CoreError::Refused("storage_executor_closed"))?;
        // Ticketing and enqueue stay under the same lock as deferred writes.
        let mut state = self.deferred.as_ref().map(|d| d.lock());
        if state.as_ref().is_some_and(|state| state.closed) {
            return refuse("storage_executor_closed");
        }
        let ticket = state.as_ref().map_or(0, |s| s.ticket + 1);
        sender
            .try_send(Item::Job(ticket, Instant::now(), job, slot))
            .map_err(|e| match e {
                std::sync::mpsc::TrySendError::Full(_) => CoreError::Refused("busy"),
                std::sync::mpsc::TrySendError::Disconnected(_) => {
                    CoreError::Refused("storage_executor_closed")
                }
            })?;
        if let Some(state) = state.as_mut() {
            state.ticket = ticket;
            state.ordered = ticket;
            if self.workspace {
                state.ordered_tickets.push_back(ticket);
            }
            state.display_tail.clear();
        }
        Ok(())
    }

    async fn submit_wait(&self, job: Work) -> CoreResult<()> {
        let slot = tokio::time::timeout(QUEUE_WAIT, self.space.clone().acquire_owned())
            .await
            .map_err(|_| CoreError::Refused("busy"))?
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?;
        self.enqueue(job, slot)
    }
    fn defer(
        &self,
        task: Option<&str>,
        prepare: Option<Prepare>,
        body: DeferredBody,
    ) -> CoreResult<u64> {
        self.defer_inner(task, prepare, body, None, false)
    }

    fn defer_history(&self, task: &str, job: history::Job) -> CoreResult<u64> {
        if !self.workspace || task.is_empty() {
            return refuse("invalid_history_task");
        }
        let immediate = matches!(job, history::Job::Acknowledged(_));
        self.defer_inner(
            Some(task),
            None,
            Box::new(|_| refuse("invalid_history_dispatch")),
            Some(job),
            immediate,
        )
    }

    fn defer_inner(
        &self,
        task: Option<&str>,
        prepare: Option<Prepare>,
        body: DeferredBody,
        history: Option<history::Job>,
        immediate: bool,
    ) -> CoreResult<u64> {
        let (Some(sender), Some(deferred)) = (self.sender.as_ref(), self.deferred.as_ref()) else {
            return refuse("storage_executor_closed");
        };
        let mut state = deferred.lock();
        if state.closed {
            return refuse("storage_executor_closed");
        }
        let first = state.len() == 0;
        let now = Instant::now();
        let ticket = state.push(now, body);
        if immediate {
            state.pending.last_mut().unwrap().1 = now;
        }
        if let Some(task) = task {
            let pending = &mut state.pending.last_mut().unwrap().2;
            pending.task = Some(task.to_owned());
            pending.prepare = prepare;
            pending.history = history;
            if self.workspace {
                state.split_display();
            }
            state.display_tail.insert(task.to_owned(), ticket);
        } else {
            state.display_tail.clear();
        }
        if (first || immediate || state.len() == DEFER_LIMIT) && !state.wake_queued {
            match sender.try_send(Item::Wake) {
                Ok(()) => state.wake_queued = true,
                // A full queue keeps the writer busy and re-examining its batch.
                Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    return refuse("storage_executor_closed");
                }
            }
        }
        Ok(ticket)
    }
}
impl Drop for Lane {
    fn drop(&mut self) {
        if let Some(deferred) = &self.deferred {
            deferred.closing.store(true, Ordering::Release);
        }
        self.sender.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
/// One owned writer and four process-lifetime read connections per logical project.
/// Shutdown joins lanes, and must be run outside a reactor just like construction.
pub struct StoreExecutor {
    _backfill: Option<super::journal::backfill::Backfill>,
    readers: Vec<Lane>,
    writer: Lane,
    next: AtomicUsize,
    orphaned: Arc<AtomicBool>,
    history_space: Arc<tokio::sync::Semaphore>,
}
impl StoreExecutor {
    #[cfg(test)]
    pub(crate) fn independent_owner_window_open(&self) -> bool {
        self.writer
            .deferred
            .as_ref()
            .is_some_and(|d| d.admission.is_open())
    }

    /// For an existing bounded blocking screen thread. This shares one of
    /// the four query-only readers and never exposes the transaction writer.
    pub fn screen_reader(&self) -> Option<Arc<Store>> {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[index].reader.clone()
    }

    pub fn open(key: ProjectKey) -> CoreResult<Self> {
        Self::open_with(key, false, false)
    }
    /// Desktop activation can overlap a short read holding the shared access
    /// lock. Retry only the unopened executor, before recovery or task dispatch.
    /// A competing scheduler has a distinct error and must fail immediately.
    pub fn open_workspace(key: ProjectKey) -> CoreResult<Self> {
        let start = Instant::now();
        let mut pause = Duration::from_millis(10);
        loop {
            match Self::open_with(key.clone(), false, true) {
                Err(e) if e.code() == "busy" && start.elapsed() < QUEUE_WAIT => {
                    std::thread::sleep(pause.min(QUEUE_WAIT.saturating_sub(start.elapsed())));
                    pause = (pause * 2).min(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }
    /// Like `open`, but for one of several same-project processes (ACP agents):
    /// opening waits briefly for another process's idle release, and this
    /// writer hands the scheduler lease over once every task is finished. A
    /// later job retakes the lease, or is refused with `scheduler_owner_busy`
    /// while another process holds it. Never two schedulers for one task.
    pub fn open_shared(key: ProjectKey) -> CoreResult<Self> {
        Self::open_with(key, true, false)
    }
    /// True once since the last call when this shared writer retook the lease and found
    /// an unfinished task left by a process that is gone: the runtime must recover it.
    pub fn take_orphaned(&self) -> bool {
        self.orphaned.swap(false, Ordering::SeqCst)
    }
    fn open_with(key: ProjectKey, shared: bool, activate_files: bool) -> CoreResult<Self> {
        let orphaned = Arc::new(AtomicBool::new(false));
        let writer = Lane::start(
            key.clone(),
            OpenMode::Initialize,
            true,
            shared,
            activate_files,
            orphaned.clone(),
            "cortex-sqlite-writer",
        )?;
        let mut readers = Vec::new();
        for n in 0..4 {
            readers.push(Lane::start(
                key.clone(),
                if activate_files {
                    OpenMode::LiveReadOnly
                } else {
                    OpenMode::RuntimeValidate
                },
                false,
                false,
                false,
                Arc::new(AtomicBool::new(false)),
                &format!("cortex-sqlite-read-{n}"),
            )?);
        }
        Ok(Self {
            _backfill: if activate_files {
                None
            } else {
                Some(super::journal::backfill::start(key)?)
            },
            writer,
            readers,
            next: AtomicUsize::new(0),
            orphaned,
            history_space: Arc::new(tokio::sync::Semaphore::new(512)),
        })
    }
    /// Run a file-backed domain operation on the owned writer lane. Publication
    /// manages its own transactions and crash intents, so it cannot be nested in
    /// write(). No other host mutation interleaves with this operation.
    pub fn publication<T: Send + 'static>(
        &self,
        body: impl FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Store(Box::new(move |store| {
                let _ = send.send(store.and_then(body));
            })),
            false,
        )?;
        Ok(recv)
    }

    /// Only plain tasks.create may bypass the display backlog. Existing
    /// task mutations and planner/release operations keep their FIFO fences.
    pub async fn create_owner_draft(
        &self,
        project: String,
        actor: String,
        request: serde_json::Value,
    ) -> CoreResult<serde_json::Value> {
        let ordered = request["payload"]
            .get("projectReleaseQualification")
            .is_some()
            || request["payload"].get("releaseQualification").is_some()
            || request["target"] != project
            || !request["ownerEpoch"].is_null();
        let identity = request["requestId"].as_str().unwrap_or_default().to_owned();
        let admission = self.writer.deferred.as_ref().unwrap().admission.clone();
        let create = move |store: &Store| {
            super::owner_commands::draft(store, &project, &actor, &request, |id| {
                admission.registered(id)
            })
        };
        if ordered || !self.writer.workspace {
            return self.owner_publication(create).await;
        }
        let create = match self.independent(None, &identity, create).await? {
            Ok(receipt) => return Ok(receipt),
            Err(unused) => unused,
        };
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Draft(Box::new(move |store| {
                let _ = send.send(store.and_then(create));
            })),
            true,
        )?;
        recv.await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?
    }

    /// Reserve space for an owner mutation on the existing ordered writer. If
    /// all reserved slots are in use, refuse before enqueue. Once enqueued,
    /// return the real result rather than treating a slow commit as a refusal.
    pub async fn owner_publication<T: Send + 'static>(
        &self,
        body: impl FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<T> {
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Store(Box::new(move |store| {
                let _ = send.send(store.and_then(body));
            })),
            true,
        )?;
        recv.await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?
    }

    /// Only for an active prompt bound to this execution. Its transcript
    /// must follow earlier updates to that task, but unrelated displays can wait.
    pub async fn prompt_publication<T: Send + 'static>(
        &self,
        execution: String,
        body: impl FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<T> {
        let body = match self
            .independent(Some(execution.clone()), &execution, body)
            .await?
        {
            Ok(receipt) => return Ok(receipt),
            Err(unused) => unused,
        };
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Transcript(
                TranscriptTarget::Prompt(execution),
                Box::new(move |store| {
                    let _ = send.send(store.and_then(body));
                }),
            ),
            true,
        )?;
        recv.await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?
    }

    /// Acknowledge one steering reply and its event after the task's earlier
    /// display rows commit. The body must authenticate the same task and
    /// may only append that task's transcript and reply event.
    pub fn write_steering_reply<T: Send + 'static>(
        &self,
        task: String,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        self.write_after_task_display(task, body)
    }

    /// Append only this channel's task-local events and receipts. Check the
    /// live authority in the same transaction that commits the receipt.
    /// Operations affecting another task or the project use the full barrier.
    pub fn write_channel_receipt<T: Send + 'static>(
        &self,
        credential: crate::channels::Credential,
        body: impl FnOnce(
                &rusqlite::Transaction<'_>,
                &crate::channels::Credential,
                &crate::channels::Identity,
            ) -> CoreResult<T>
            + Send
            + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        self.write_after_task_display(credential.display_task().to_owned(), move |db| {
            let current = crate::channels::authenticate(
                db,
                &credential.channel_id,
                credential.secret(),
                true,
            )?;
            if current.task != credential.display_task() {
                return refuse("channel_identity_changed");
            }
            body(db, &credential, &current)
        })
    }

    /// Publish this task's permission receipt after earlier display jobs.
    pub fn publish_permission_receipt(
        &self,
        task: String,
        body: impl FnOnce(&Store) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<()>>> {
        if !self.writer.workspace || task.is_empty() {
            return self.publication(body);
        }
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Transcript(
                TranscriptTarget::Task(task),
                Box::new(move |store| {
                    let _ = send.send(store.and_then(body));
                }),
            ),
            false,
        )?;
        Ok(recv)
    }

    fn write_after_task_display<T: Send + 'static>(
        &self,
        task: String,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        if !self.writer.workspace || task.is_empty() {
            return self.write(body);
        }
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Transcript(
                TranscriptTarget::Task(task),
                Box::new(move |store| {
                    let _ = send.send(store.and_then(|store| store.write(body)));
                }),
            ),
            false,
        )?;
        Ok(recv)
    }

    /// Deliver a channel-local read or its receipt after this task's earlier
    /// displays. The credential selects the queue, never the authority. Any
    /// receipt mutation must also verify the identity inside its transaction.
    pub fn tool_read<T: Send + 'static>(
        &self,
        credential: crate::channels::Credential,
        body: impl FnOnce(
                &Store,
                &crate::channels::Credential,
                &crate::channels::Identity,
            ) -> CoreResult<T>
            + Send
            + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        let task = credential.display_task().to_owned();
        let run = move |store: &Store| {
            let current = store.channel_identity(&credential, true)?;
            if current.task != credential.display_task() {
                return refuse("channel_identity_changed");
            }
            body(store, &credential, &current)
        };
        if !self.writer.workspace || task.is_empty() {
            return self.publication(run);
        }
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer.submit(
            Work::Transcript(
                TranscriptTarget::Task(task),
                Box::new(move |store| {
                    let _ = send.send(store.and_then(run));
                }),
            ),
            false,
        )?;
        Ok(recv)
    }

    /// Wait briefly for ordinary writer queue space before accepting a job.
    /// A full-queue timeout happens before enqueue; after admission, return only
    /// the actual operation result. Accepted jobs keep the ordinary FIFO order.
    pub async fn publication_wait<T: Send + 'static>(
        &self,
        body: impl FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<T> {
        let (send, recv) = tokio::sync::oneshot::channel();
        self.writer
            .submit_wait(Work::Store(Box::new(move |store| {
                let _ = send.send(store.and_then(body));
            })))
            .await?;
        recv.await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?
    }

    /// One transaction body on the writer lane, committed with `synchronous=FULL`. It
    /// may share its transaction with the bodies queued beside it (group commit, see
    /// [`GROUP_LIMIT`]): it runs in its own savepoint, so its failure rolls back only
    /// it, and its reply arrives only after the shared COMMIT.
    pub fn write<T: Send + 'static>(
        &self,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        let (send, recv) = tokio::sync::oneshot::channel();
        // Grouped with the write bodies queued beside it (see [`group`]); the reply
        // waits for the shared COMMIT.
        self.writer.submit(
            Work::Tx(Box::new(move |tx| -> (bool, Reply) {
                match tx.and_then(body) {
                    Ok(value) => (
                        true,
                        Box::new(move |committed: CoreResult<()>| {
                            let _ = send.send(committed.map(|()| value));
                        }),
                    ),
                    Err(error) => (
                        false,
                        Box::new(move |_| {
                            let _ = send.send(Err(error));
                        }),
                    ),
                }
            })),
            false,
        )?;
        Ok(recv)
    }
    /// Queue a display-only write on the writer lane without waiting for it. Writes
    /// deferred together commit in ONE transaction (each in its own savepoint, so a
    /// failing one is rolled back alone). The first submission after idle is due
    /// immediately. Continuing submissions wait for companions for up to
    /// [`DEFER_WINDOW`], or until [`DEFER_LIMIT`] are pending. A busy writer can delay
    /// the batch. Deferred writes run before any ordinary writer job submitted after them
    /// (so every later write, a turn's settle event included, sees them committed and
    /// ordered first), and when the executor shuts down. The outcome is never reported.
    /// A process killed before the commit loses the pending writes: never use this
    /// for authority, lifecycle or any state another write relies on.
    /// A batch committed on its own uses `synchronous=NORMAL` (see [`Store::write_relaxed`]);
    /// one committed in a group with an ordinary write uses that group's FULL commit.
    /// Returns the write's ticket (see [`Self::submitted`]).
    pub fn write_deferred(
        &self,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        self.writer.defer(None, None, Box::new(body))
    }
    /// A display-only submission can interrupt coalescing for its own task
    /// without fragmenting unrelated conversations. All other writes form
    /// a global boundary. Workspace drains independent tasks round-robin, preserving each task’s order.
    pub fn write_display(
        &self,
        task: &str,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        self.writer.defer(Some(task), None, Box::new(body))
    }

    /// Async bounded submission for streamed history. The permit is held by the
    /// deferred transaction body and released only after the body has run.
    pub async fn write_display_async(
        &self,
        task: &str,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        let permit = self
            .history_space
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?;
        self.write_display(task, move |tx| {
            let result = body(tx);
            drop(permit);
            result
        })
    }

    pub async fn acquire_history_permit(&self) -> CoreResult<tokio::sync::OwnedSemaphorePermit> {
        self.history_space
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))
    }

    /// Queue a display message with an independent file append. The fallback
    /// runs inside SQLite when an earlier operation may change its binding.
    pub fn write_stream(
        &self,
        task: &str,
        prepare: impl FnOnce(&rusqlite::Connection) -> CoreResult<StreamAppend> + Send + 'static,
        fallback: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        self.writer.defer(
            Some(task),
            Some(Prepare::Custom(Box::new(prepare))),
            Box::new(fallback),
        )
    }

    /// A live message can extend a synced, unpublished range on later
    /// drains. Reuse its validated targets only until an ordered fence.
    pub fn write_live(
        &self,
        task: &str,
        key: String,
        text: impl FnOnce() -> String + Send + 'static,
        bind: impl FnOnce(&rusqlite::Connection) -> CoreResult<Vec<LiveTarget>> + Send + 'static,
        fallback: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        self.writer.defer(
            Some(task),
            Some(Prepare::Live(live::Input {
                key,
                text: Box::new(text),
                file_bind: None,
                bind: Box::new(bind),
            })),
            Box::new(fallback),
        )
    }

    pub fn write_live_file(
        &self,
        task: &str,
        key: String,
        text: impl FnOnce() -> String + Send + 'static,
        file_bind: impl FnOnce(&FileDisplay<'_>) -> CoreResult<Vec<LiveTarget>> + Send + 'static,
        bind: impl FnOnce(&rusqlite::Connection) -> CoreResult<Vec<LiveTarget>> + Send + 'static,
        fallback: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + 'static,
    ) -> CoreResult<u64> {
        self.writer.defer(
            Some(task),
            Some(Prepare::Live(live::Input {
                key,
                text: Box::new(text),
                file_bind: self.task_history_available().then(|| Box::new(file_bind) as live::FileBind),
                bind: Box::new(bind),
            })),
            Box::new(fallback),
        )
    }

    /// Check the boundary and extend the caller's pending text atomically
    /// with respect to ticket admission and draining. Never enqueue in extend.
    pub fn extend_display(&self, task: &str, ticket: u64, extend: impl FnOnce() -> bool) -> bool {
        let Some(deferred) = &self.writer.deferred else {
            return false;
        };
        let state = deferred.lock();
        state.display_tail.get(task) == Some(&ticket) && extend()
    }
    /// The ticket of the newest job or deferred write submitted to the writer lane. A
    /// deferred write whose ticket is still the newest has nothing ordered after it yet.
    pub fn submitted(&self) -> u64 {
        self.writer.deferred.as_ref().map_or(0, |d| d.lock().ticket)
    }
    pub fn read<T: Send + 'static>(
        &self,
        body: impl FnOnce(&rusqlite::Connection) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        let (send, recv) = tokio::sync::oneshot::channel();
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[index].submit(
            Work::Store(Box::new(move |store| {
                let _ = send.send(store.and_then(|store| store.read(body)));
            })),
            false,
        )?;
        Ok(recv)
    }
    /// Run a read-only domain operation on the reader pool: a WAL snapshot on a reader
    /// connection, never queued behind the writer lane or its fsync. The store it gets
    /// refuses every write with `storage_read_lane`; an operation that needs one (a
    /// crash reconciliation, say) is then repeated whole through [`Self::publication`].
    pub fn read_store<T: Send + 'static>(
        &self,
        body: impl FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<T>>> {
        let (send, recv) = tokio::sync::oneshot::channel();
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[index].submit(
            Work::Store(Box::new(move |store| {
                let _ = send.send(store.and_then(body));
            })),
            false,
        )?;
        Ok(recv)
    }
}

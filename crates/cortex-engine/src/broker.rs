//! Private Linux MCP broker. Python oracle: engine/broker.py:36-222,382-579.
//! Same-user/ancestry checks are not hostile-code isolation.
use crate::{wire, Error, FutureResult, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    task::{JoinHandle, JoinSet},
};

pub trait Handler: Send + Sync + 'static {
    fn handle<'a>(&'a self, request: Value) -> FutureResult<'a, Option<Value>>;
    /// Expected names for the currently authenticated channel; absence is not evidence.
    fn expected_tools(&self) -> FutureResult<'_, Vec<String>> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    /// Only an explicitly identified, independent read can share a lane.
    fn independent(&self, _request: &Value) -> bool {
        false
    }
    fn cancellable_read(&self, request: &Value) -> bool {
        self.independent(request)
    }
    /// A serialized mutation that is bound to its own request lifetime: it
    /// observes `notifications/cancelled` and the launch budget through
    /// [`command_cancellation`] before its first effect.
    fn request_bound(&self, _request: &Value) -> bool {
        false
    }
    fn authorize_independent_reply<'a>(&'a self, _request: &'a Value) -> FutureResult<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
impl Handler for crate::gateway::Gateway {
    fn handle<'a>(&'a self, request: Value) -> FutureResult<'a, Option<Value>> {
        Box::pin(async move { Ok(self.handle(request).await) })
    }
    fn expected_tools(&self) -> FutureResult<'_, Vec<String>> {
        Box::pin(self.expected_tools())
    }
    fn independent(&self, request: &Value) -> bool {
        self.independent_read(request)
    }
    fn cancellable_read(&self, request: &Value) -> bool {
        request["params"]["name"] == "read_batch" || self.independent(request)
    }
    fn request_bound(&self, request: &Value) -> bool {
        self.request_bound_mutation(request)
    }
    fn authorize_independent_reply<'a>(&'a self, request: &'a Value) -> FutureResult<'a, ()> {
        Box::pin(self.authorize_read_reply(request))
    }
}

const READ_SLOTS: usize = 4;
const WRITE_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) struct RequestLane {
    reads: Arc<Semaphore>,
    serial: Arc<Semaphore>,
}

pub(crate) fn request_lane() -> Arc<RequestLane> {
    Arc::new(RequestLane {
        reads: Arc::new(Semaphore::new(READ_SLOTS)),
        serial: Arc::new(Semaphore::new(1)),
    })
}

/// Bound unstarted work below the observed 300-second caller timeout. This
/// is Cortex's launch budget, not the command's post-launch execution timeout.
const COMMAND_LAUNCH_BUDGET: Duration = Duration::from_secs(240);
// Read ahead only far enough for the independent read slots and one barrier.
// Backpressure a full queue after fencing any command whose cancellation could
// be hidden while the reader is blocked.
const INGRESS_SLOTS: usize = READ_SLOTS + 1;
/// Barriers held while a command is active; beyond this the reader applies
/// backpressure and ingress fences uncommitted payloads as overloaded.
const DEFERRED_BARRIERS: usize = 16;

/// How long before a wire request's launch budget runs out a command still queued for
/// launch admission is parked: the call answers that the command is queued and will run,
/// and the command keeps its place in the admission queue under [`CommandRequest::park`].
pub const COMMAND_PARK_MARGIN: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct CommandRequest {
    closed: watch::Receiver<bool>,
    launch: Arc<Mutex<LaunchBudget>>,
    memory_wait_seen: watch::Sender<bool>,
    overloaded: Arc<std::sync::atomic::AtomicBool>,
}

struct LaunchBudget {
    deadline_ns: u64,
    parked: bool,
    explicitly_cancelled: bool,
    waiting_for_memory: bool,
    paused_at: Option<u64>,
}

impl LaunchBudget {
    fn deadline(&self, now: u64) -> u64 {
        self.deadline_ns
            .saturating_add(self.paused_at.map_or(0, |start| now.saturating_sub(start)))
    }
}

fn boot_time_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_BOOTTIME is monotonic across the service and its Linux supervisors.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

/// Check the same absolute deadline next to payload release, including in the
/// trusted supervisor process. Missing clock evidence fails closed.
pub fn launch_deadline_expired(deadline: Option<u64>) -> bool {
    deadline.is_some_and(|deadline| boot_time_ns().is_none_or(|now| now >= deadline))
}

impl CommandRequest {
    pub fn new(closed: watch::Receiver<bool>, budget: Duration) -> Self {
        let deadline_ns = boot_time_ns()
            .and_then(|now| now.checked_add(u64::try_from(budget.as_nanos()).ok()?))
            .unwrap_or(0);
        Self {
            closed,
            memory_wait_seen: watch::channel(false).0,
            launch: Arc::new(Mutex::new(LaunchBudget {
                deadline_ns,
                parked: false,
                explicitly_cancelled: false,
                waiting_for_memory: false,
                paused_at: None,
            })),
            overloaded: Arc::new(false.into()),
        }
    }

    pub fn deadline(&self) -> u64 {
        let launch = self.launch.lock().unwrap();
        boot_time_ns().map_or(0, |now| launch.deadline(now))
    }

    /// The time left before the launch deadline (zero once it passed or without clock
    /// evidence).
    pub fn remaining(&self) -> Duration {
        Duration::from_nanos(
            self.deadline()
                .saturating_sub(boot_time_ns().unwrap_or(u64::MAX)),
        )
    }

    /// Whether the call already answered that this command is queued.
    pub fn parked(&self) -> bool {
        self.launch.lock().unwrap().parked
    }

    /// Detach a still-unlaunched command from its wire call: the call can answer
    /// "queued, will run" while the command keeps waiting for launch admission for at
    /// most `admission` more. Every clone of this request sees the new deadline, and a
    /// later wire close no longer refuses the launch. Explicit MCP cancellation still
    /// refuses the launch. Refused (false) when the request was already cancelled or
    /// expired: that command must not launch.
    pub fn park(&self, admission: Duration) -> bool {
        let mut launch = self.launch.lock().unwrap();
        if launch.explicitly_cancelled {
            return false;
        }
        if launch.parked {
            return true;
        }
        let Some(now) = boot_time_ns() else {
            return false;
        };
        if *self.closed.borrow() || now >= launch.deadline_ns {
            return false;
        }
        let Some(deadline) = u64::try_from(admission.as_nanos())
            .ok()
            .and_then(|budget| now.checked_add(budget))
        else {
            return false;
        };
        launch.deadline_ns = deadline;
        launch.parked = true;
        launch.paused_at = launch.waiting_for_memory.then_some(now);
        true
    }

    /// The caller still needs its queued reply within the transport budget.
    /// Once parked, charge only time outside an observed memory wait.
    pub fn set_waiting_for_memory(&self, waiting: bool) {
        let mut launch = self.launch.lock().unwrap();
        if launch.waiting_for_memory == waiting {
            return;
        }
        launch.waiting_for_memory = waiting;
        if waiting {
            self.memory_wait_seen.send_replace(true);
        }
        if !launch.parked {
            return;
        }
        let Some(now) = boot_time_ns() else {
            launch.deadline_ns = 0;
            launch.paused_at = None;
            return;
        };
        launch.deadline_ns = launch.deadline(now);
        launch.paused_at = (waiting && now < launch.deadline_ns).then_some(now);
    }

    /// A coordinator defers its host reply only if admission has actually
    /// waited for memory, including a wait that ended before the reply timer.
    pub async fn wait_for_memory_observation(&self) {
        let mut seen = self.memory_wait_seen.subscribe();
        let _ = seen.wait_for(|observed| *observed).await;
    }

    pub fn refusal(&self) -> Option<&'static str> {
        let launch = self.launch.lock().unwrap();
        if launch.explicitly_cancelled {
            Some("command_cancelled_before_start")
        } else if *self.closed.borrow() && !launch.parked {
            Some(
                if self.overloaded.load(std::sync::atomic::Ordering::Relaxed) {
                    "command_ingress_overloaded_before_start"
                } else {
                    "command_cancelled_before_start"
                },
            )
        } else if boot_time_ns().is_none_or(|now| now >= launch.deadline(now)) {
            Some("command_request_expired_before_start")
        } else {
            None
        }
    }

    pub async fn wait_until_closed(mut self) -> &'static str {
        loop {
            if let Some(code) = self.refusal() {
                return code;
            }
            let remaining = self
                .deadline()
                .saturating_sub(boot_time_ns().unwrap_or(u64::MAX));
            // Periodic rechecks also cover a suspended host, which may advance
            // CLOCK_BOOTTIME further than the async timer's clock.
            let delay = Duration::from_nanos(remaining).min(Duration::from_millis(250));
            tokio::select! {
                _ = tokio::time::sleep(delay) => {},
                changed = self.closed.changed() => {
                    if changed.is_err() {
                        // A successfully written reply may have handed off an
                        // authorized monitor. The absolute deadline still applies.
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
}

tokio::task_local! {
    static COMMAND_REQUEST: CommandRequest;
}

/// Keep the exact originating request lifetime when an authorized monitor
/// is handed off to a task. Non-wire/internal callers have no wire request.
pub fn command_cancellation() -> Option<CommandRequest> {
    COMMAND_REQUEST.try_with(Clone::clone).ok()
}

/// Run `call` as the wire request `request`, as the dispatcher runs a command call
/// (for a caller that drives a handler without the wire, such as a test).
pub async fn with_command_request<F: std::future::Future>(
    request: CommandRequest,
    call: F,
) -> F::Output {
    COMMAND_REQUEST.scope(request, call).await
}

struct CommandSignal {
    close: watch::Sender<bool>,
    request: CommandRequest,
}

type CommandIds = Arc<Mutex<BTreeMap<String, CommandSignal>>>;
type ReadIds = Arc<Mutex<BTreeMap<String, Arc<std::sync::atomic::AtomicBool>>>>;

struct ActiveRead {
    key: String,
    ids: ReadIds,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl ActiveRead {
    fn cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for ActiveRead {
    fn drop(&mut self) {
        self.ids.lock().unwrap().remove(&self.key);
    }
}

struct ActiveCommand {
    id: Value,
    key: String,
    registered: CommandIds,
    request: CommandRequest,
    armed: bool,
}

impl ActiveCommand {
    fn explicitly_cancelled(&self) -> bool {
        self.request.launch.lock().unwrap().explicitly_cancelled
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveCommand {
    fn drop(&mut self) {
        let mut ids = self.registered.lock().unwrap();
        if let Some(signal) = ids.remove(&self.key).filter(|_| self.armed) {
            signal.close.send_replace(true);
        }
    }
}

fn request_id(id: &Value) -> bool {
    id.as_i64().is_some() || id.as_str().is_some_and(|s| s.len() <= 256)
}

type IngressFrame = (Value, Option<ActiveCommand>, Option<ActiveRead>);

async fn ingest<R: tokio::io::AsyncRead + Unpin>(
    read: R,
    frames: tokio::sync::mpsc::Sender<IngressFrame>,
    ids: CommandIds,
    handler: &dyn Handler,
    budget: Duration,
) -> Result<()> {
    let mut read = tokio::io::BufReader::new(read);
    let reads = ReadIds::default();
    loop {
        let Some(frame) = wire::read_frame(&mut read).await? else {
            // The input can half-close while the peer still reads terminal
            // output, but it no longer authorizes any uncommitted payload.
            for signal in ids.lock().unwrap().values() {
                signal.close.send_replace(true);
            }
            return Ok(());
        };
        if frame["jsonrpc"] == "2.0"
            && frame["method"] == "notifications/cancelled"
            && frame.get("id").is_none()
        {
            let id = &frame["params"]["requestId"];
            if request_id(id) {
                let key = id.to_string();
                if let Some(signal) = ids.lock().unwrap().get(&key) {
                    signal.request.launch.lock().unwrap().explicitly_cancelled = true;
                    signal.close.send_replace(true);
                }
                if let Some(cancelled) = reads.lock().unwrap().get(&key) {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            continue;
        }
        let command = if tool_call(&frame)
            && (matches!(
                frame["params"]["name"].as_str(),
                Some("command_run" | "outside_command")
            ) || handler.request_bound(&frame))
        {
            let id = frame["id"].clone();
            let key = id.to_string();
            let (cancel, closed) = watch::channel(false);
            let request = CommandRequest::new(closed, budget);
            {
                let mut registered = ids.lock().unwrap();
                if registered.contains_key(&key) || reads.lock().unwrap().contains_key(&key) {
                    return Err(Error::Protocol);
                }
                registered.insert(
                    key.clone(),
                    CommandSignal {
                        close: cancel,
                        request: request.clone(),
                    },
                );
            }
            Some(ActiveCommand {
                id,
                key,
                registered: ids.clone(),
                request,
                armed: true,
            })
        } else {
            None
        };
        let cancellable_read =
            if command.is_none() && tool_call(&frame) && handler.cancellable_read(&frame) {
                let key = frame["id"].to_string();
                let mut active = reads.lock().unwrap();
                if active.contains_key(&key) || ids.lock().unwrap().contains_key(&key) {
                    return Err(Error::Protocol);
                }
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                active.insert(key.clone(), cancelled.clone());
                Some(ActiveRead {
                    key,
                    ids: reads.clone(),
                    cancelled,
                })
            } else {
                None
            };
        match frames.try_send((frame, command, cancellable_read)) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(frame)) => {
                for signal in ids.lock().unwrap().values() {
                    // This stream can no longer read cancellation promptly.
                    // Fence uncommitted payloads without losing the connection
                    // or suppressing their request-scoped refusal replies.
                    if !*signal.close.borrow() {
                        signal
                            .request
                            .overloaded
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        signal.close.send_replace(true);
                    }
                }
                frames.send(frame).await.map_err(|_| Error::Closed)?;
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return Err(Error::Closed),
        }
        // Let dispatch consume a ready frame before reading another coalesced one.
        tokio::task::yield_now().await;
    }
}

fn tool_call(request: &Value) -> bool {
    let args = &request["params"];
    request["jsonrpc"] == "2.0"
        && request["method"] == "tools/call"
        && request.get("id").is_some_and(request_id)
        && args.as_object().is_some_and(|p| {
            p.keys()
                .all(|key| matches!(key.as_str(), "name" | "arguments" | "_meta"))
        })
        && args["name"].is_string()
        && args.get("arguments").is_none_or(Value::is_object)
}

type CommandResult = (Result<Option<Value>>, OwnedSemaphorePermit);

type ReadResult = (
    String,
    Value,
    Result<Option<Value>>,
    OwnedSemaphorePermit,
    Option<ActiveRead>,
);

async fn send<W: tokio::io::AsyncWrite + Unpin>(write: &mut W, reply: &Value) -> Result<()> {
    // A peer that stops draining its end must eventually release the shared
    // permits. A timed-out partial frame closes the connection.
    tokio::time::timeout(WRITE_DEADLINE, wire::write_frame(write, reply))
        .await
        .map_err(|_| Error::Closed)?
}

/// A single wire writer preserves whole replies. Each read retains its request
/// identity until it has been reauthorized and written. A barrier drains all
/// earlier calls from this stream and takes every slot shared by the broker.
pub(crate) async fn serve_requests<R, W>(
    read: R,
    write: W,
    handler: Arc<dyn Handler>,
    lane: Arc<RequestLane>,
    check: impl Fn() -> Result<()>,
    observe_list: impl Fn(&Value, Option<Vec<String>>),
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    serve_with_budget(
        read,
        write,
        handler,
        lane,
        check,
        observe_list,
        COMMAND_LAUNCH_BUDGET,
    )
    .await
}

async fn serve_with_budget<R, W>(
    read: R,
    write: W,
    handler: Arc<dyn Handler>,
    lane: Arc<RequestLane>,
    check: impl Fn() -> Result<()>,
    observe_list: impl Fn(&Value, Option<Vec<String>>),
    budget: Duration,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let (tx, rx) = tokio::sync::mpsc::channel(INGRESS_SLOTS);
    let ingress = ingest(read, tx, CommandIds::default(), handler.as_ref(), budget);
    let dispatch = dispatch_requests(rx, write, handler.clone(), lane, check, observe_list);
    tokio::pin!(ingress, dispatch);
    tokio::select! {
        result = &mut ingress => { result?; dispatch.await },
        result = &mut dispatch => result,
    }
}

async fn dispatch_requests<W: tokio::io::AsyncWrite + Unpin>(
    mut frames: tokio::sync::mpsc::Receiver<IngressFrame>,
    mut write: W,
    handler: Arc<dyn Handler>,
    lane: Arc<RequestLane>,
    check: impl Fn() -> Result<()>,
    observe_list: impl Fn(&Value, Option<Vec<String>>),
) -> Result<()> {
    async fn publish<W: tokio::io::AsyncWrite + Unpin>(
        write: &mut W,
        handler: &dyn Handler,
        check: &impl Fn() -> Result<()>,
        ids: &mut BTreeSet<String>,
        completed: Option<std::result::Result<ReadResult, tokio::task::JoinError>>,
    ) -> Result<()> {
        let (key, request, result, _slot, read) =
            completed.ok_or(Error::Closed)?.map_err(|_| Error::Closed)?;
        if let Some(mut reply) = result? {
            if reply.get("id") != request.get("id") {
                return Err(Error::Protocol);
            }
            if reply.get("result").is_some()
                && handler.authorize_independent_reply(&request).await.is_err()
            {
                reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32001,
                    "message":"authority_refused: channel_authority_refused",
                    "data":{"code":"channel_authority_refused","retryable":false}}});
            }
            if !read.as_ref().is_some_and(ActiveRead::cancelled) {
                check()?;
                send(write, &reply).await?;
            }
        }
        ids.remove(&key);
        Ok(())
    }

    async fn publish_command<W: tokio::io::AsyncWrite + Unpin>(
        write: &mut W,
        check: &impl Fn() -> Result<()>,
        active: &mut Option<ActiveCommand>,
        completed: Option<std::result::Result<CommandResult, tokio::task::JoinError>>,
    ) -> Result<()> {
        let (result, _serial) = completed.ok_or(Error::Closed)?.map_err(|_| Error::Closed)?;
        let command = active.take().ok_or(Error::Protocol)?;
        if let Some(reply) = result? {
            if reply.get("id") != Some(&command.id) {
                return Err(Error::Protocol);
            }
            if !command.explicitly_cancelled() {
                check()?;
                send(write, &reply).await?;
            }
        }
        // A completed handoff may have returned a running receipt. Disarm the
        // cancellation signal rather than stopping its supervised continuation.
        command.disarm();
        Ok(())
    }

    let mut pending = JoinSet::new();
    let mut ids = BTreeSet::new();
    let mut commands = JoinSet::new();
    let mut active: Option<ActiveCommand> = None;
    // Barriers that arrived while a command was active. The reader keeps
    // ingesting (so cancellations and independent reads are seen) while they
    // wait; they start in arrival order once the command settles.
    let mut deferred: VecDeque<IngressFrame> = VecDeque::new();
    let mut closed = false;
    'requests: loop {
        let next = if active.is_none() && !deferred.is_empty() {
            deferred.pop_front()
        } else if closed && active.is_none() {
            break;
        } else if pending.len() == READ_SLOTS {
            tokio::select! {
                completed = pending.join_next() => {
                    publish(&mut write, handler.as_ref(), &check, &mut ids, completed).await?;
                }
                completed = commands.join_next(), if active.is_some() => {
                    publish_command(&mut write, &check, &mut active, completed).await?;
                }
            }
            continue;
        } else {
            loop {
                tokio::select! {
                    next = frames.recv(), if !closed && deferred.len() < DEFERRED_BARRIERS => {
                        if next.is_some() {
                            break next;
                        }
                        closed = true;
                        if active.is_none() {
                            continue 'requests;
                        }
                    }
                    completed = pending.join_next(), if !pending.is_empty() => {
                        publish(&mut write, handler.as_ref(), &check, &mut ids, completed).await?;
                    }
                    completed = commands.join_next(), if active.is_some() => {
                        publish_command(&mut write, &check, &mut active, completed).await?;
                        if closed || !deferred.is_empty() {
                            continue 'requests;
                        }
                    }
                }
            }
        };
        let Some((request, command, read)) = next else {
            break;
        };
        check()?;
        let id = request.get("id").map(Value::to_string);
        if id.as_ref().is_some_and(|id| ids.contains(id))
            || active
                .as_ref()
                .is_some_and(|cmd| request.get("id") == Some(&cmd.id))
        {
            // An ambiguous in-flight id cannot be safely answered twice.
            return Err(Error::Protocol);
        }
        if read.as_ref().is_some_and(ActiveRead::cancelled) {
            continue;
        }
        let args = &request["params"];
        let callable = tool_call(&request);
        let independent = callable && handler.independent(&request);
        if independent {
            let key = id.unwrap();
            let acquire = lane.reads.clone().acquire_owned();
            tokio::pin!(acquire);
            let slot = loop {
                tokio::select! {
                    permit = &mut acquire => break permit.map_err(|_| Error::Closed)?,
                    completed = pending.join_next(), if !pending.is_empty() => {
                        publish(&mut write, handler.as_ref(), &check, &mut ids, completed).await?;
                    }
                    completed = commands.join_next(), if active.is_some() => {
                        publish_command(&mut write, &check, &mut active, completed).await?;
                    }
                }
            };
            check()?;
            if read.as_ref().is_some_and(ActiveRead::cancelled) {
                continue;
            }
            ids.insert(key.clone());
            let handler = handler.clone();
            // The authorization refresh needs only the request's identity and
            // tool, never retains a duplicate copy of model arguments.
            let identity = json!({"jsonrpc":"2.0","id":request["id"],"method":"tools/call",
                "params":{"name":args["name"]}});
            pending
                .spawn(async move { (key, identity, handler.handle(request).await, slot, read) });
        } else {
            // A barrier never starts before the active command or an earlier
            // deferred barrier. Hold it and keep reading frames instead of
            // blocking the reader on a command that may await an owner decision.
            if active.is_some() {
                deferred.push_back((request, command, read));
                continue;
            }
            while !pending.is_empty() {
                publish(
                    &mut write,
                    handler.as_ref(),
                    &check,
                    &mut ids,
                    pending.join_next().await,
                )
                .await?;
            }
            let serial = lane
                .serial
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Closed)?;
            let barrier = lane
                .reads
                .clone()
                .acquire_many_owned(READ_SLOTS as u32)
                .await
                .map_err(|_| Error::Closed)?;
            check()?;
            if read.as_ref().is_some_and(ActiveRead::cancelled) {
                continue;
            }
            if let Some(command) = command {
                let lifetime = command.request.clone();
                active = Some(command);
                // Reads have their own authenticated lane. Mutations still
                // queue on serial; an earlier read barrier still drained.
                drop(barrier);
                let handler = handler.clone();
                commands.spawn(async move {
                    let result = COMMAND_REQUEST
                        .scope(lifetime, handler.handle(request))
                        .await;
                    (result, serial)
                });
                continue;
            }
            let listing = request["method"] == "tools/list";
            let initializing = request["method"] == "initialize";
            if let Some(reply) = handler.handle(request).await? {
                if read.as_ref().is_some_and(ActiveRead::cancelled) {
                    continue;
                }
                check()?;
                let expected = if listing {
                    handler.expected_tools().await.ok()
                } else {
                    None
                };
                send(&mut write, &reply).await?;
                if listing || initializing {
                    observe_list(&reply, expected);
                }
            }
        }
    }
    while !pending.is_empty() {
        publish(
            &mut write,
            handler.as_ref(),
            &check,
            &mut ids,
            pending.join_next().await,
        )
        .await?;
    }
    while !pending.is_empty() {
        publish(
            &mut write,
            handler.as_ref(),
            &check,
            &mut ids,
            pending.join_next().await,
        )
        .await?;
    }
    Ok(())
}
/// Only brokers construct ACP entries. No channel secret or relay token is serialized.
#[derive(Clone, Serialize)]
pub struct RelayEntry {
    name: String,
    command: PathBuf,
    args: Vec<String>,
    env: Vec<Value>,
}
impl RelayEntry {
    /// A service-owned stdio server that needs no broker, channel or secret (the
    /// side chat's read-only project files): an absolute existing executable,
    /// plain arguments and no environment.
    pub fn stdio(name: &str, command: &Path, args: Vec<String>) -> Result<Self> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || matches!(name, "cortex" | "worker" | "coordinator")
            || !command.is_absolute()
            || !command.is_file()
            || args.iter().any(|a| a.contains('\0'))
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            name: name.into(),
            command: command.into(),
            args,
            env: vec![],
        })
    }
}

pub struct Broker {
    endpoint: PathBuf,
    directory: PathBuf,
    // Pins the parent used by the short /proc endpoint for the broker lifetime.
    _parent: fs::File,
    root: Arc<Mutex<Option<(u32, u64)>>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    receipt: Arc<Mutex<ToolsReceipt>>,
    lost_generation: watch::Receiver<Option<(u64, &'static str)>>,
}
fn identity(pid: u32) -> Result<(u32, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let tail = text.rsplit_once(')').ok_or(Error::Forbidden)?.1;
    let fields: Vec<_> = tail.split_whitespace().collect();
    Ok((
        fields
            .get(1)
            .ok_or(Error::Forbidden)?
            .parse()
            .map_err(|_| Error::Forbidden)?,
        fields
            .get(19)
            .ok_or(Error::Forbidden)?
            .parse()
            .map_err(|_| Error::Forbidden)?,
    ))
}
fn descendant(mut pid: u32, root: (u32, u64)) -> bool {
    if !identity(root.0).is_ok_and(|(_, start)| start == root.1) {
        return false;
    }
    for _ in 0..64 {
        if pid == root.0 {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        match identity(pid) {
            Ok((parent, _)) => pid = parent,
            Err(_) => return false,
        }
    }
    false
}
/// Metadata only. Unobserved/closed/incomplete is never readiness evidence.
#[derive(Clone, Debug, Serialize)]
pub struct ToolsReceipt {
    pub generation: u64,
    pub state: String,
    pub tool_count: Option<usize>,
    pub tool_names: Vec<String>,
    pub schema_digests: BTreeMap<String, String>,
    pub missing_required_tools: Vec<String>,
    pub worker_result_submit_present: Option<bool>,
}
impl Default for ToolsReceipt {
    fn default() -> Self {
        Self {
            generation: 0,
            state: "not_observed".into(),
            tool_count: None,
            tool_names: vec![],
            schema_digests: BTreeMap::new(),
            missing_required_tools: vec![],
            worker_result_submit_present: None,
        }
    }
}
impl ToolsReceipt {
    fn observe(generation: u64, reply: &Value, expected: Option<Vec<String>>) -> Self {
        let mut r = Self {
            generation,
            ..Self::default()
        };
        let Some(expected) = expected else {
            r.state = "incomplete".into();
            return r;
        };
        r.missing_required_tools = expected;
        let Some(tools) = reply["result"]["tools"].as_array() else {
            r.state = "incomplete".into();
            return r;
        };
        let mut malformed = reply["result"]
            .get("nextCursor")
            .is_some_and(|v| !v.is_null());
        let mut names = BTreeSet::new();
        let mut valid = BTreeSet::new();
        for t in tools {
            let Some(name) = t["name"].as_str() else {
                malformed = true;
                continue;
            };
            let okay = !name.is_empty()
                && names.insert(name.to_owned())
                && t["inputSchema"]["type"] == "object";
            if okay {
                valid.insert(name.to_owned());
            } else {
                malformed = true;
            }
            r.schema_digests.insert(
                name.into(),
                format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&t["inputSchema"]).unwrap())
                ),
            );
        }
        r.tool_names = names.into_iter().collect();
        r.tool_count = Some(tools.len());
        r.missing_required_tools.retain(|n| !valid.contains(n));
        r.worker_result_submit_present = Some(valid.contains("result_submit"));
        r.state = if malformed || !r.missing_required_tools.is_empty() {
            "incomplete"
        } else {
            "complete"
        }
        .into();
        r
    }
}
struct ConnectionGuard {
    receipt: Arc<Mutex<ToolsReceipt>>,
    generation: u64,
    lost: watch::Sender<Option<(u64, &'static str)>>,
    initialized: std::sync::atomic::AtomicBool,
    close_reason: Option<&'static str>,
}
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut r = self.receipt.lock().unwrap();
        if r.generation == self.generation {
            let established = r.state == "complete"
                && self.initialized.load(std::sync::atomic::Ordering::Relaxed);
            r.state = "closed".into();
            if established {
                if let Some(reason) = self.close_reason {
                    self.lost.send_replace(Some((self.generation, reason)));
                }
            }
        }
    }
}
fn equal(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize
    }
    diff == 0
}
fn private_dir(parent: &Path) -> Result<(PathBuf, String)> {
    if !parent.is_absolute() {
        return Err(Error::Invalid);
    }
    let mut random = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token = random
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let dir = parent.join(format!("cortex-mcp-{}", &token[..24]));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok((dir, token))
}
use std::os::unix::fs::DirBuilderExt;
impl Broker {
    pub fn new(parent: &Path, handler: Arc<dyn Handler>) -> Result<Self> {
        let (directory, token) = private_dir(parent)?;
        let setup = (|| -> Result<(UnixListener, fs::File, PathBuf)> {
            let parent = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(parent)?;
            // sockaddr_un has only 108 bytes, regardless of PATH_MAX. Keep the
            // socket in its private directory but address it through a pinned
            // parent fd, so long project/TMPDIR paths do not prevent startup.
            let endpoint = PathBuf::from(format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                parent.as_raw_fd()
            ))
            .join(directory.file_name().ok_or(Error::Invalid)?)
            .join("broker.sock");
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(directory.join("relay.token"))?;
            f.write_all(token.as_bytes())?;
            let listener = UnixListener::bind(&endpoint)?;
            fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))?;
            Ok((listener, parent, endpoint))
        })();
        let (listener, parent, endpoint) = match setup {
            Ok(l) => l,
            Err(e) => {
                let _ = fs::remove_dir_all(&directory);
                return Err(e);
            }
        };
        let root = Arc::new(Mutex::new(None));
        let (stop, mut stopped) = watch::channel(false);
        let (lost, lost_generation) = watch::channel(None);
        let roots = root.clone();
        let receipt = Arc::new(Mutex::new(ToolsReceipt::default()));
        let observation = receipt.clone();
        let lane = request_lane();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _=stopped.changed()=>break,
                    Some(_)=clients.join_next(),if !clients.is_empty()=>{},
                    accepted=listener.accept()=>{
                        let Ok((mut stream,_))=accepted else{break};
                        if clients.len()>=16{continue}
                        let handler=handler.clone();let roots=roots.clone();let token=token.clone();let observation=observation.clone();
                        let lane=lane.clone();let lost=lost.clone();
                        clients.spawn(async move{
                            let peer=stream.peer_cred().map_err(|_|Error::Forbidden)?;
                            let root=(*roots.lock().unwrap()).ok_or(Error::Forbidden)?;
                            if peer.uid()!=unsafe{libc::geteuid()} || !peer.pid().is_some_and(|p|p>1&&descendant(p as u32,root)){return Err(Error::Forbidden)}
                            let auth=async{
                                let mut bytes=Vec::new();
                                loop{let b=stream.read_u8().await?;if b==b'\n'{break}if bytes.len()>=128{return Err(Error::Forbidden)}bytes.push(b)}
                                if !equal(&bytes,token.as_bytes()){return Err(Error::Forbidden)}
                                Ok(())
                            };
                            tokio::time::timeout(Duration::from_secs(5),auth).await.map_err(|_|Error::Unknown)??;
                            let generation={let mut r=observation.lock().unwrap();let g=r.generation+1;*r=ToolsReceipt{generation:g,..ToolsReceipt::default()};g};
                            let mut guard=ConnectionGuard{receipt:observation.clone(),generation,lost,initialized:false.into(),close_reason:None};
                            let (r,w)=stream.into_split();
                            let result = serve_requests(r,w,handler,lane,
                                || if identity(root.0).is_ok_and(|(_,s)|s==root.1) {Ok(())} else {Err(Error::Forbidden)},
                                |reply, expected| {
                                    if reply["result"]["protocolVersion"].is_string() {
                                        guard.initialized.store(true,std::sync::atomic::Ordering::Relaxed);
                                        return;
                                    }
                                    let mut receipt=observation.lock().unwrap();
                                    if receipt.generation==generation && (receipt.state=="not_observed" || reply.get("error").is_some()) {
                                        *receipt=ToolsReceipt::observe(generation,reply,expected);
                                    }
                                }
                            ).await;
                            guard.close_reason = Some(match &result {
                                Ok(()) => "peer_eof",
                                Err(Error::Unknown) => "reply_deadline",
                                Err(Error::Protocol | Error::FrameTooLarge) => "protocol",
                                Err(Error::Forbidden) => "engine_identity_lost",
                                Err(Error::Io) => "io",
                                Err(_) => "stream_closed",
                            });
                            result
                        });
                    }
                }
            }
            clients.abort_all();
            while clients.join_next().await.is_some() {}
        });
        Ok(Self {
            endpoint,
            directory,
            _parent: parent,
            root,
            stop,
            task: Some(task),
            receipt,
            lost_generation,
        })
    }
    /// Bind once, immediately after launching the owned engine; never accept a model PID.
    pub fn bind_engine(&self, pid: u32) -> Result<()> {
        if pid <= 1 {
            return Err(Error::Invalid);
        }
        let (_, start) = identity(pid)?;
        let mut root = self.root.lock().unwrap();
        if root.is_some() {
            return Err(Error::Busy);
        }
        *root = Some((pid, start));
        Ok(())
    }
    pub fn entry(&self, name: &str, relay: &Path) -> Result<RelayEntry> {
        if name.is_empty()
            || matches!(name, "worker" | "coordinator")
            || !relay.is_absolute()
            || !relay.is_file()
        {
            return Err(Error::Invalid);
        }
        Ok(RelayEntry {
            name: name.into(),
            command: relay.into(),
            args: vec![self.endpoint.to_string_lossy().into_owned()],
            env: vec![],
        })
    }
    /// File-backed engines read role instructions from this private file for the broker's lifetime.
    pub fn write_model_instructions(&self, text: &str) -> Result<PathBuf> {
        let path = self.directory.join("model-instructions.md");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(text.as_bytes())?;
        Ok(path)
    }
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }
    /// The broker's private directory: its socket, relay token and the
    /// session's model instructions.
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn tools_receipt(&self) -> ToolsReceipt {
        self.receipt.lock().unwrap().clone()
    }

    /// Wait until the engine has completed MCP discovery on this broker.
    ///
    /// OpenCode snapshots its Code Mode catalogue at the first prompt.  A
    /// session/new reply therefore is not sufficient evidence that the Cortex
    /// tools are available.  Polling the receipt also deliberately tolerates a
    /// broker reconnect: a closed/incomplete generation is not terminal while
    /// the bounded startup window remains.
    pub async fn wait_tools_ready(&self, timeout: Duration) -> Result<ToolsReceipt> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let receipt = self.tools_receipt();
            if receipt.state == "complete" {
                return Ok(receipt);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Refused("opencode_mcp_not_ready"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Only a channel that completed discovery can report session transport
    /// loss. A newer connection supersedes a closed older generation.
    pub async fn transport_lost(&self) -> &'static str {
        let mut observed = self.lost_generation.clone();
        loop {
            let loss = *observed.borrow_and_update();
            if let Some((generation, reason)) = loss {
                let current = self.receipt.lock().unwrap();
                if current.generation == generation && current.state == "closed" {
                    return reason;
                }
            }
            if observed.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            task.await.map_err(|_| Error::Io)?
        }
        Ok(())
    }
}
impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            task.abort()
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}
/// Secret-free executable adapter: reads the owner-only, no-follow token file.
pub async fn relay(endpoint: &Path) -> Result<()> {
    if !endpoint.is_absolute() {
        return Err(Error::Invalid);
    }
    let dir = endpoint.parent().ok_or(Error::Invalid)?;
    let info = fs::symlink_metadata(dir)?;
    if !info.is_dir() || info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o077 != 0 {
        return Err(Error::Forbidden);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("relay.token"))?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != unsafe { libc::geteuid() }
        || info.mode() & 0o077 != 0
        || info.len() > 128
    {
        return Err(Error::Forbidden);
    }
    let mut token = String::new();
    Read::take(&mut file, 129).read_to_string(&mut token)?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Forbidden);
    }
    let mut stream = UnixStream::connect(endpoint).await?;
    stream.write_all(format!("{token}\n").as_bytes()).await?;
    let (mut r, mut w) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let upload = async {
        tokio::io::copy(&mut stdin, &mut w).await?;
        w.shutdown().await
    };
    // stdin may close while a reply is only partly written. Keep this same
    // download future alive across that half-close, including buffered bytes.
    let download = async {
        tokio::io::copy(&mut r, &mut stdout).await?;
        stdout.flush().await
    };
    tokio::pin!(download);
    tokio::select! {
        result=upload=>{result?;download.await?;},
        result=&mut download=>{result?;},
    }
    Ok(())
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{mpsc, Notify};

    struct Fixture {
        started: mpsc::UnboundedSender<Value>,
        slow: Notify,
        fast: Notify,
        revoked: AtomicBool,
    }
    impl Handler for Fixture {
        fn handle<'a>(&'a self, request: Value) -> FutureResult<'a, Option<Value>> {
            Box::pin(async move {
                let id = request["id"].clone();
                self.started.send(id.clone()).map_err(|_| Error::Closed)?;
                match request["params"]["name"].as_str() {
                    Some("slow" | "barrier") => self.slow.notified().await,
                    Some("command_run") => {
                        if let Some(wire_request) = command_cancellation() {
                            if request["params"]["arguments"]["park"] == true {
                                assert!(wire_request.park(Duration::from_secs(60)));
                                self.started
                                    .send(json!("parked"))
                                    .map_err(|_| Error::Closed)?;
                            }
                            let closed = tokio::select! {
                                biased;
                                code = wire_request.clone().wait_until_closed() => Some(code),
                                _ = self.slow.notified() => wire_request.refusal(),
                            };
                            if let Some(code) = closed {
                                let observation = if code == "command_cancelled_before_start" {
                                    "cancelled"
                                } else {
                                    code
                                };
                                self.started
                                    .send(json!(observation))
                                    .map_err(|_| Error::Closed)?;
                                if request["params"]["arguments"]["reply_to_refusal"] == true {
                                    return Ok(Some(
                                        json!({"jsonrpc":"2.0","id":id,"result":{"refusal":code}}),
                                    ));
                                }
                                return Ok(None);
                            }
                        } else {
                            self.slow.notified().await;
                        }
                        if let Some(marker) = request["params"]["arguments"]["marker"].as_str() {
                            assert!(std::process::Command::new("/usr/bin/touch")
                                .arg(marker)
                                .status()
                                .unwrap()
                                .success());
                        }
                    }
                    Some("fast") => self.fast.notified().await,
                    Some("edit") => {
                        let refusal = command_cancellation().and_then(|r| r.refusal());
                        self.started
                            .send(json!(refusal.unwrap_or("edit_applied")))
                            .map_err(|_| Error::Closed)?;
                    }
                    _ => {}
                }
                Ok(Some(
                    json!({"jsonrpc":"2.0","id":id,"result":{"identity":id}}),
                ))
            })
        }
        fn independent(&self, request: &Value) -> bool {
            matches!(
                request["params"]["name"].as_str(),
                Some("slow" | "fast" | "read" | "project_read")
            )
        }
        fn cancellable_read(&self, request: &Value) -> bool {
            request["params"]["name"] == "read_batch" || self.independent(request)
        }
        fn request_bound(&self, request: &Value) -> bool {
            request["params"]["name"] == "edit"
        }
        fn authorize_independent_reply<'a>(&'a self, _request: &'a Value) -> FutureResult<'a, ()> {
            Box::pin(async {
                if self.revoked.load(Ordering::Acquire) {
                    Err(Error::Forbidden)
                } else {
                    Ok(())
                }
            })
        }
    }
    fn request(id: Value, name: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})
    }
    fn connection() -> (
        Arc<Fixture>,
        mpsc::UnboundedReceiver<Value>,
        tokio::io::DuplexStream,
        JoinHandle<Result<()>>,
    ) {
        connection_with_budget(COMMAND_LAUNCH_BUDGET)
    }

    fn connection_with_budget(
        budget: Duration,
    ) -> (
        Arc<Fixture>,
        mpsc::UnboundedReceiver<Value>,
        tokio::io::DuplexStream,
        JoinHandle<Result<()>>,
    ) {
        let (started, events) = mpsc::unbounded_channel();
        let handler = Arc::new(Fixture {
            started,
            slow: Notify::new(),
            fast: Notify::new(),
            revoked: AtomicBool::new(false),
        });
        let (client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let serve = tokio::spawn(serve_with_budget(
            r,
            w,
            handler.clone(),
            request_lane(),
            || Ok(()),
            |_, _| {},
            budget,
        ));
        (handler, events, client, serve)
    }

    #[tokio::test]
    async fn an_admission_wait_does_not_stall_project_read_or_reorder_mutations() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(10), "command_run"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            wire::write_frame(&mut w, &request(json!(11), "project_read"))
                .await
                .unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            assert_eq!(events.recv().await.unwrap(), 11);
            wire::write_frame(&mut w, &request(json!(12), "mutation"))
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), events.recv())
                    .await
                    .is_err()
            );
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 10);
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 12);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .expect("project_read must return before the command wait is released");
    }

    #[tokio::test]
    async fn a_waiting_command_keeps_the_reader_open_for_reads_and_cancellation() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(10), "command_run"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            // A queued write and a second command wait behind the first.
            wire::write_frame(&mut w, &request(json!(11), "edit"))
                .await
                .unwrap();
            wire::write_frame(&mut w, &request(json!(12), "command_run"))
                .await
                .unwrap();
            // Reads after the queued barriers still complete while the command waits.
            for id in [13, 14] {
                wire::write_frame(&mut w, &request(json!(id), "project_read"))
                    .await
                    .unwrap();
                assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], id);
                assert_eq!(events.recv().await.unwrap(), id);
            }
            // The reader still sees cancellation of the queued write.
            wire::write_frame(
                &mut w,
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                    "params":{"requestId":11}}),
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(events.try_recv().is_err(), "queued work started early");
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 10);
            // The cancelled write starts only to record its refusal, never to apply.
            assert_eq!(events.recv().await.unwrap(), 11);
            assert_eq!(
                events.recv().await.unwrap(),
                "command_cancelled_before_start"
            );
            assert_eq!(events.recv().await.unwrap(), 12);
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 12);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .expect("reads and cancellation must be ingested while a command waits");
    }

    #[tokio::test]
    async fn an_expired_queued_write_sees_its_expiry_before_its_effect() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) =
                connection_with_budget(Duration::from_millis(200));
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(10), "barrier"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            wire::write_frame(&mut w, &request(json!(11), "edit"))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 10);
            assert_eq!(events.recv().await.unwrap(), 11);
            assert_eq!(
                events.recv().await.unwrap(),
                "command_request_expired_before_start"
            );
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn disconnected_request_cannot_launch_when_admission_clears() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let marker = std::env::temp_dir().join(format!(
                "broker-disconnected-request-{}",
                std::process::id()
            ));
            assert!(!marker.exists());
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            let mut command = request(json!(10), "command_run");
            command["params"]["arguments"]["marker"] = json!(marker);
            wire::write_frame(&mut w, &command).await.unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            wire::write_frame(&mut w, &request(json!(11), "project_read"))
                .await
                .unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            assert_eq!(events.recv().await.unwrap(), 11);
            assert!(!marker.exists());
            drop((r, w));
            let cancelled = tokio::time::timeout(Duration::from_millis(300), events.recv()).await;
            handler.slow.notify_one();
            let _ = serve.await.unwrap();
            let launched = marker.exists();
            if launched {
                std::fs::remove_file(&marker).unwrap();
            }
            assert!(
                !launched,
                "disconnected request launched after admission cleared"
            );
            assert_eq!(cancelled.unwrap().unwrap(), "cancelled");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn expired_command_behind_a_serial_barrier_does_not_get_a_new_budget() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) =
                connection_with_budget(Duration::from_millis(300));
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            let marker =
                std::env::temp_dir().join(format!("broker-expired-request-{}", std::process::id()));
            assert!(!marker.exists());
            let mut command = request(json!(21), "command_run");
            command["params"]["arguments"]["marker"] = json!(marker);
            wire::write_frame(&mut w, &request(json!(20), "barrier"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 20);
            wire::write_frame(&mut w, &command).await.unwrap();
            // The caller's transport stays open and sends no cancel notification.
            tokio::time::sleep(Duration::from_millis(500)).await;
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 20);
            assert_eq!(events.recv().await.unwrap(), 21);
            handler.slow.notify_one();
            assert_eq!(
                events.recv().await.unwrap(),
                "command_request_expired_before_start"
            );
            assert!(!marker.exists());
            wire::write_frame(&mut w, &request(json!(22), "project_read"))
                .await
                .unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 22);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_burst_of_reads_is_backpressured_without_closing_the_connection() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, mut serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            let count = READ_SLOTS + INGRESS_SLOTS + 3;
            for id in 0..READ_SLOTS {
                wire::write_frame(&mut w, &request(json!(id), "slow"))
                    .await
                    .unwrap();
                assert_eq!(events.recv().await.unwrap(), id);
            }
            for id in READ_SLOTS..count {
                wire::write_frame(&mut w, &request(json!(id), "project_read"))
                    .await
                    .unwrap();
            }
            assert!(tokio::time::timeout(Duration::from_millis(50), &mut serve)
                .await
                .is_err());
            handler.slow.notify_waiters();
            let mut replies = BTreeSet::new();
            for _ in 0..count {
                let reply = wire::read_frame(&mut r).await.unwrap().unwrap();
                assert!(replies.insert(reply["id"].as_u64().unwrap() as usize));
            }
            assert_eq!(replies, (0..count).collect());
            wire::write_frame(&mut w, &request(json!(count), "project_read"))
                .await
                .unwrap();
            assert_eq!(
                wire::read_frame(&mut r).await.unwrap().unwrap()["id"],
                count
            );
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancellation_skips_a_queued_read_and_keeps_unrelated_calls() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(10), "barrier"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            wire::write_frame(&mut w, &request(json!("11"), "project_read"))
                .await
                .unwrap();
            wire::write_frame(&mut w, &request(json!(11), "project_read"))
                .await
                .unwrap();
            wire::write_frame(&mut w, &request(json!("batch"), "read_batch"))
                .await
                .unwrap();
            wire::write_frame(
                &mut w,
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":"11"}}),
            )
            .await
            .unwrap();
            wire::write_frame(
                &mut w,
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":"batch"}}),
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 10);
            assert_eq!(events.recv().await.unwrap(), 11);
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            wire::write_frame(&mut w, &request(json!(12), "result_submit"))
                .await
                .unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 12);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn overfull_ingress_fences_a_queued_command_and_keeps_the_connection() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(10), "barrier"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            let mut command = request(json!(11), "command_run");
            command["params"]["arguments"]["reply_to_refusal"] = json!(true);
            wire::write_frame(&mut w, &command).await.unwrap();
            for id in 0..=INGRESS_SLOTS {
                let read = request(json!(20 + id), "project_read");
                wire::write_frame(&mut w, &read).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            handler.slow.notify_one();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 10);
            assert_eq!(events.recv().await.unwrap(), 11);
            handler.slow.notify_one();
            assert_eq!(
                events.recv().await.unwrap(),
                "command_ingress_overloaded_before_start"
            );
            let mut replies = BTreeSet::new();
            for _ in 0..=INGRESS_SLOTS + 1 {
                let reply = wire::read_frame(&mut r).await.unwrap().unwrap();
                let id = reply["id"].as_u64().unwrap();
                if id == 11 {
                    assert_eq!(
                        reply["result"]["refusal"],
                        "command_ingress_overloaded_before_start"
                    );
                }
                replies.insert(id);
            }
            assert_eq!(
                replies,
                std::iter::once(11)
                    .chain(20..=20 + INGRESS_SLOTS as u64)
                    .collect()
            );
            let submission = request(json!(40), "result_submit");
            wire::write_frame(&mut w, &submission).await.unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 40);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn only_exact_request_cancellation_ends_a_queued_command() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (_handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            let cancelled = |id| json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
            wire::write_frame(&mut w, &request(json!(10), "command_run")).await.unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            wire::write_frame(&mut w, &cancelled(json!("10"))).await.unwrap();
            wire::write_frame(&mut w, &request(json!(11), "project_read")).await.unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            assert_eq!(events.recv().await.unwrap(), 11);
            wire::write_frame(&mut w, &cancelled(json!(10))).await.unwrap();
            assert_eq!(events.recv().await.unwrap(), "cancelled");
            wire::write_frame(&mut w, &request(json!(12), "mutation")).await.unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 12);
            assert_eq!(events.recv().await.unwrap(), 12);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_reaches_a_parked_command_before_its_reply() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (_handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            let mut call = request(json!(10), "command_run");
            call["params"]["arguments"] = json!({"park":true,"reply_to_refusal":true});
            wire::write_frame(&mut w, &call).await.unwrap();
            assert_eq!(events.recv().await.unwrap(), 10);
            assert_eq!(events.recv().await.unwrap(), "parked");
            wire::write_frame(
                &mut w,
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                    "params":{"requestId":10}}),
            )
            .await
            .unwrap();
            assert_eq!(events.recv().await.unwrap(), "cancelled");
            wire::write_frame(&mut w, &request(json!(11), "project_read"))
                .await
                .unwrap();
            assert_eq!(wire::read_frame(&mut r).await.unwrap().unwrap()["id"], 11);
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn independent_ids_overlap_and_the_fragmented_barrier_stays_in_order() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!(1), "slow"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), 1);
            wire::write_frame(&mut w, &request(json!("1"), "fast"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), "1");

            let barrier = request(json!("barrier"), "mutation");
            let encoded = serde_json::to_vec(&barrier).unwrap();
            w.write_all(&encoded[..encoded.len() / 2]).await.unwrap();
            tokio::task::yield_now().await;
            handler.fast.notify_one();
            assert_eq!(
                wire::read_frame(&mut r).await.unwrap().unwrap()["result"]["identity"],
                "1"
            );
            w.write_all(&encoded[encoded.len() / 2..]).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            wire::write_frame(&mut w, &request(json!("after"), "read"))
                .await
                .unwrap();
            w.shutdown().await.unwrap();
            assert!(events.try_recv().is_err());

            handler.slow.notify_one();
            for id in [json!(1), json!("barrier"), json!("after")] {
                let reply = wire::read_frame(&mut r).await.unwrap().unwrap();
                assert_eq!(reply["id"], id);
                assert_eq!(reply["result"]["identity"], id);
            }
            assert_eq!(events.recv().await.unwrap(), "barrier");
            assert_eq!(events.recv().await.unwrap(), "after");
            assert!(wire::read_frame(&mut r).await.unwrap().is_none());
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_independent_result_is_withheld_when_authority_is_lost() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            wire::write_frame(&mut w, &request(json!("owned"), "slow"))
                .await
                .unwrap();
            assert_eq!(events.recv().await.unwrap(), "owned");
            handler.revoked.store(true, Ordering::Release);
            handler.slow.notify_one();
            let reply = wire::read_frame(&mut r).await.unwrap().unwrap();
            assert_eq!(reply["id"], "owned");
            assert_eq!(reply["error"]["data"]["code"], "channel_authority_refused");
            assert!(reply.get("result").is_none());
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn receipts_compare_each_scoped_catalogue_and_detect_missing_tools() {
        let source: Value = serde_json::from_str(include_str!("../schema/tools.json")).unwrap();
        for key in source["catalogues"].as_object().unwrap().keys() {
            let parts: Vec<_> = key.split(':').collect();
            // Catalogue keys use role|profile|stage.
            let parts = if parts.len() == 3 {
                parts
            } else {
                key.split('|').collect()
            };
            if parts.len() != 3 {
                continue;
            }
            let tools = crate::schema::catalogue(
                parts[0],
                (!parts[1].is_empty()).then_some(parts[1]),
                Some(parts[2]),
            )
            .unwrap();
            let expected: Vec<String> = tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect();
            let reply = json!({"result":{"tools":tools}});
            assert_eq!(
                ToolsReceipt::observe(1, &reply, Some(expected.clone())).state,
                "complete",
                "{key}"
            );
            if let Some(first) = expected.first() {
                let mut missing = reply.clone();
                missing["result"]["tools"].as_array_mut().unwrap().remove(0);
                let receipt = ToolsReceipt::observe(1, &missing, Some(expected.clone()));
                assert_eq!(receipt.state, "incomplete", "{key}");
                assert_eq!(receipt.missing_required_tools, vec![first.clone()]);
            }
        }
        for stage in ["handoff", "active_steering", "owner_decision"] {
            let Ok(tools) = crate::schema::catalogue("coordinator", None, Some(stage)) else {
                continue;
            };
            let expected: Vec<String> = tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect();
            let reply = json!({"result":{"tools":tools}});
            assert_eq!(
                ToolsReceipt::observe(1, &reply, Some(expected.clone())).state,
                "complete",
                "{stage}"
            );
            if let Some(first) = expected.first() {
                let mut missing = reply.clone();
                missing["result"]["tools"].as_array_mut().unwrap().remove(0);
                assert_eq!(
                    ToolsReceipt::observe(1, &missing, Some(expected.clone()))
                        .missing_required_tools,
                    vec![first.clone()]
                );
            }
        }
        assert_eq!(
            ToolsReceipt::observe(1, &json!({"result":{"tools":[]}}), None).state,
            "incomplete"
        );
    }

    #[tokio::test]
    async fn a_fifth_read_waits_for_one_of_the_four_slots() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (handler, mut events, client, serve) = connection();
            let (r, mut w) = tokio::io::split(client);
            let mut r = tokio::io::BufReader::new(r);
            for id in 0..=READ_SLOTS {
                wire::write_frame(&mut w, &request(json!(id), "slow"))
                    .await
                    .unwrap();
            }
            let mut started = BTreeSet::new();
            for _ in 0..READ_SLOTS {
                started.insert(events.recv().await.unwrap().as_u64().unwrap());
            }
            assert_eq!(started, (0..READ_SLOTS as u64).collect());
            assert!(events.try_recv().is_err());
            handler.slow.notify_one();
            let finished = wire::read_frame(&mut r).await.unwrap().unwrap()["id"]
                .as_u64()
                .unwrap();
            assert!(started.contains(&finished));
            assert_eq!(events.recv().await.unwrap(), READ_SLOTS as u64);
            handler.slow.notify_waiters();
            for _ in 0..READ_SLOTS {
                assert!(wire::read_frame(&mut r).await.unwrap().is_some());
            }
            w.shutdown().await.unwrap();
            serve.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod park_tests {
    use super::*;

    /// A queued command parked before its wire budget ran out keeps a fresh admission
    /// deadline shared by every clone, and a later wire close does not refuse it.
    #[tokio::test]
    async fn a_parked_request_outlives_its_wire_budget_and_close() {
        let (close, closed) = watch::channel(false);
        let request = CommandRequest::new(closed, Duration::from_millis(200));
        let monitor = request.clone();
        assert!(request.remaining() <= Duration::from_millis(200));
        assert!(!monitor.parked());
        assert!(request.park(Duration::from_secs(60)));
        assert!(monitor.parked());
        assert!(monitor.remaining() > Duration::from_secs(50));
        assert_eq!(monitor.deadline(), request.deadline());
        tokio::time::sleep(Duration::from_millis(300)).await;
        close.send_replace(true);
        assert_eq!(monitor.refusal(), None);
        // The parked deadline still bounds the launch.
        let short = CommandRequest::new(watch::channel(false).1, Duration::from_secs(5));
        assert!(short.park(Duration::from_millis(50)));
        assert_eq!(
            short.clone().wait_until_closed().await,
            "command_request_expired_before_start"
        );
    }

    #[tokio::test]
    async fn parked_memory_wait_preserves_remaining_budget_across_wire_close() {
        let (close, closed) = watch::channel(false);
        let wire = CommandRequest::new(closed, Duration::from_secs(5));
        let monitor = wire.clone();
        monitor.set_waiting_for_memory(true);
        assert!(wire.park(Duration::from_millis(100)));
        close.send_replace(true);
        assert!(tokio::time::timeout(
            Duration::from_millis(200),
            monitor.clone().wait_until_closed()
        )
        .await
        .is_err());
        assert_eq!(wire.refusal(), None);
        monitor.set_waiting_for_memory(false);
        let resumed = wire.deadline();
        monitor.set_waiting_for_memory(false);
        assert_eq!(wire.deadline(), resumed);
        assert_eq!(
            wire.wait_until_closed().await,
            "command_request_expired_before_start"
        );
        monitor.set_waiting_for_memory(true);
        assert_eq!(
            monitor.refusal(),
            Some("command_request_expired_before_start")
        );
    }

    /// A request already cancelled or expired cannot be parked: it never launches.
    #[tokio::test]
    async fn a_cancelled_or_expired_request_is_not_parked() {
        let (close, closed) = watch::channel(false);
        let cancelled = CommandRequest::new(closed, Duration::from_secs(5));
        close.send_replace(true);
        assert!(!cancelled.park(Duration::from_secs(60)));
        assert_eq!(cancelled.refusal(), Some("command_cancelled_before_start"));
        let expired = CommandRequest::new(watch::channel(false).1, Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!expired.park(Duration::from_secs(60)));
        assert_eq!(
            expired.refusal(),
            Some("command_request_expired_before_start")
        );
    }
}

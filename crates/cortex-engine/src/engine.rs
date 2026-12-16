//! ACP v1 worker connection, correlation and supervised process lifetime.
//! Python oracle: src/cortex_runtime/engine/client.py:159-237,
//! process.py:917-1299, session_manager.py:802-902,1082-1284,
//! permissions.py:370-501. Core owns permission decisions and durable identity.
use crate::{environment::LaunchSpec, wire, Error, FutureResult, Result};
use cortex_core::ports::ProcessObservation;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot, watch, Mutex as AsyncMutex},
    task::JoinHandle,
};

/// Policy belongs to Core, not engine-native options or model JSON.
pub trait PermissionPolicy: Send + Sync + 'static {
    fn authority(&self) -> FutureResult<'_, ()>;
    /// The transport may wait for this exact pending prompt's terminal reply.
    /// This is distinct from permission or authority to start another call.
    fn completed_prompt(&self, _session: &str) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn decide<'a>(
        &'a self,
        session: &'a str,
        request_id: &'a Value,
        turn_generation: u64,
        request: &'a Value,
    ) -> FutureResult<'a, PermissionDecision>;
}
pub const TERMINAL_PROMPT_GRACE: Duration = Duration::from_secs(10);
const EVENT_QUEUE_CAPACITY: usize = 256;
/// How long a deliberately stopped engine's stdout is still read and discarded: the
/// supervised termination (SIGTERM, then SIGKILL after 2 s) plus a margin.
const TERMINATION_DRAIN: Duration = Duration::from_millis(3500);
pub enum PermissionDecision {
    Cancelled,
    Selected(String),
}
#[derive(Debug)]
pub enum Event {
    Update(Value),
    UnknownNotification,
    LateOrDuplicateReply,
    TransportClosed,
}
type Pending = Arc<Mutex<HashMap<u64, PendingCall>>>;
struct PendingCall {
    reply: oneshot::Sender<Result<(Value, bool)>>,
    prompt: Option<PromptActivity>,
    load_session: Option<String>,
}

// The numeric RPC code alone also covers other missing resources. Bind
// the adapter's typed error to this exact session/load request.
fn missing_session(load_session: Option<&str>, error: &Value) -> bool {
    load_session.is_some_and(|id| {
        !id.is_empty()
            && error["code"].as_i64() == Some(-32002)
            && error["data"]["sessionId"].as_str() == Some(id)
            && error["data"].get("uri").is_none()
    })
}

#[test]
fn session_loss_requires_the_exact_load_request_and_matching_typed_resource() {
    let missing = json!({"code":-32002,"data":{"sessionId":"saved"}});
    assert!(missing_session(Some("saved"), &missing));
    assert!(!missing_session(None, &missing));
    assert!(!missing_session(Some("other"), &missing));
    for error in [
        json!({"code":-32002,"message":"Session not found: saved"}),
        json!({"code":-32002,"data":{"uri":"saved","sessionId":"saved"}}),
        json!({"code":-32603,"data":{"sessionId":"saved"}}),
    ] {
        assert!(!missing_session(Some("saved"), &error));
    }
}

struct PromptActivity {
    session: String,
    notice: Option<String>,
    anonymous_text: Option<bool>,
    work: bool,
    /// MCP calls belonging to this live prompt. A tombstone prevents a
    /// duplicate or terminal call id from being reused by a later request in
    /// the same prompt.
    mcp_calls: HashMap<String, Option<String>>,
    /// Display facts (server, tool, bounded redacted arguments) of every MCP call
    /// the engine started in this prompt, by call id, for an owner card that a
    /// correlated approval still reaches. Never an authority.
    mcp_display: HashMap<String, Value>,
}

impl PromptActivity {
    fn observe(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some(
                "available_commands_update"
                | "current_mode_update"
                | "config_option_update"
                | "session_info_update",
            ) => {}
            Some("agent_message_chunk")
                if self.notice.is_none() && update["content"]["type"] == "text" =>
            {
                // Some pinned v1 adapters echo their terminal error as one text
                // update. Retain it in-flight only, never in the decoded error.
                self.notice = update["content"]["text"]
                    .as_str()
                    .filter(|s| s.len() <= 4096 && !s.trim().is_empty())
                    .map(|s| s.trim().to_owned());
                self.work |= self.notice.is_none();
            }
            _ => self.work = true,
        }
    }

    // The pinned Codex ACP v1 adapter emits app-server warnings as single
    // anonymous text chunks. Ordinary assistant output from that adapter has
    // an item/message ID. This is a display observation, not provider metadata.
    fn observe_codex_warning(&mut self, params: &Value) {
        let update = &params["update"];
        if update["sessionUpdate"] == "notice" {
            if update["severity"] == "warning"
                && matches!(
                    update["title"].as_str(),
                    Some(
                        "This request has been flagged for possible cybersecurity risk."
                            | "This content was flagged for possible biological risk."
                    )
                )
            {
                self.anonymous_text = Some(self.anonymous_text.is_none());
            }
            return;
        }
        if update["sessionUpdate"] != "agent_message_chunk"
            || update.get("messageId").is_some()
            || update["content"]["type"] != "text"
        {
            return;
        }
        let exact = params.as_object().is_some_and(|fields| fields.len() == 2)
            && update.as_object().is_some_and(|fields| fields.len() == 2)
            && update["content"]
                .as_object()
                .is_some_and(|fields| fields.len() == 2)
            && matches!(
                update["content"]["text"].as_str(),
                Some(
                    "Warning: This request has been flagged for possible cybersecurity risk.\n\n"
                        | "Warning: This content was flagged for possible biological risk.\n\n"
                )
            );
        self.anonymous_text = Some(self.anonymous_text.is_none() && exact);
    }

    fn before_work(&self, error: &Value) -> bool {
        !self.work
            && self.notice.as_ref().is_none_or(|text| {
                // Equality recognizes an echo of this exact RPC error, not a rate
                // limit from prose. The RPC still needs an allowlisted typed code.
                [error["message"].as_str(), error["data"]["message"].as_str()]
                    .into_iter()
                    .flatten()
                    .any(|message| message.trim() == text)
            })
    }

    fn observe_mcp(&mut self, update: &Value) {
        let Some(id) = update["toolCallId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
        else {
            return;
        };
        let event = update["sessionUpdate"].as_str();
        let status = update["status"].as_str();
        if let Some(binding) = self.mcp_calls.get_mut(id) {
            if event == Some("tool_call")
                || (event == Some("tool_call_update")
                    && matches!(status, Some("completed" | "failed" | "cancelled")))
            {
                *binding = None;
                self.mcp_display.remove(id);
            }
            return;
        }
        // Keep seen IDs through the prompt so an ambiguous or consumed ID
        // cannot acquire another identity. Match the engine's request limit.
        if event != Some("tool_call") || self.mcp_calls.len() >= 4096 {
            return;
        }
        let input = &update["rawInput"];
        let binding = if update["_meta"]["is_mcp_tool_call"] == true
            && update["kind"] == "execute"
            && matches!(status, Some("pending" | "in_progress"))
            && input["server"] == "cortex"
        {
            input["tool"]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 128
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .map(str::to_owned)
        } else {
            None
        };
        if update["_meta"]["is_mcp_tool_call"] == true {
            if let Some(display) = mcp_display(input) {
                self.mcp_display.insert(id.to_owned(), display);
            }
        }
        self.mcp_calls.insert(id.to_owned(), binding);
    }

    /// The display facts of the started MCP call an approval names by call id.
    fn mcp_display(&self, params: &Value) -> Option<Value> {
        if params["_meta"]["is_mcp_tool_approval"] != true {
            return None;
        }
        self.mcp_display
            .get(params["toolCall"]["toolCallId"].as_str()?)
            .cloned()
    }

    fn take_mcp(&mut self, params: &Value) -> Option<String> {
        let call = &params["toolCall"];
        if params["_meta"]["is_mcp_tool_approval"] != true
            || call["kind"] != "execute"
            || call["status"] != "pending"
            || call.get("name").is_some()
            || call.get("rawInput").is_some()
        {
            return None;
        }
        self.mcp_calls.get_mut(call["toolCallId"].as_str()?)?.take()
    }
}
/// Request field the Codex reader adds to an MCP tool-call approval it can correlate
/// with a started MCP call: `{server, tool, arguments}` for the owner card only
/// (`arguments` is bounded, redacted JSON text). Classification never reads it.
pub const MCP_CALL_DISPLAY: &str = "cortexMcpCall";
const MCP_DISPLAY_ARGUMENTS: usize = 2000;

/// `{server, tool, arguments}` from a codex-acp MCP call's raw input.
fn mcp_display(input: &Value) -> Option<Value> {
    let name = |v: &Value| {
        v.as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .map(|s| redact(s))
    };
    let server = name(&input["server"])?;
    let tool = name(&input["tool"])?;
    let arguments = input.get("arguments").filter(|a| !a.is_null()).map(|a| {
        let text = redact(&a.to_string());
        let mut bounded: String = text.chars().take(MCP_DISPLAY_ARGUMENTS).collect();
        if bounded.len() < text.len() {
            bounded.push('…');
        }
        bounded
    });
    Some(json!({"server": server, "tool": tool, "arguments": arguments}))
}

#[derive(Default)]
struct Loading {
    session: String,
    updates: u64,
    requests: u64,
}
/// What an engine replayed while loading a session: observed, never acted on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Replay {
    /// History `session/update` notifications dropped by the reader.
    pub updates: u64,
    /// Requests the engine made of the client during the replay (permission requests
    /// are answered `cancelled`, anything else is refused).
    pub requests: u64,
}
struct Inner {
    writer: AsyncMutex<tokio::process::ChildStdin>,
    pending: Pending,
    next: AtomicU64,
    closed: AtomicBool,
    shutdown: watch::Sender<bool>,
    sessions: Mutex<HashMap<String, Arc<AtomicU8>>>,
    creation_unknown: AtomicBool,
    initialized: AtomicU8,
    prompt_caps: Mutex<Value>,
    /// `agentCapabilities.loadSession` as the engine's own `initialize` reply stated it.
    load_session: AtomicBool,
    /// The session a `session/load` is replaying. Its history arrives as ordinary
    /// `session/update` notifications ahead of the reply; they are counted and dropped
    /// here, never delivered as events, and a permission request made while loading is
    /// always cancelled (the session is not ready, so the policy is never asked).
    loading: Mutex<Option<Loading>>,
    generations: Mutex<HashMap<String, Arc<AtomicU64>>>,
    /// Request id of the outstanding `session/new`. Its reply registers the new
    /// session in the reader itself, before the reply is delivered: an engine may
    /// send that session's first update right behind the reply (claude-agent-acp
    /// sends `available_commands_update` on a 0 ms timer), and the reader treats
    /// an update for an unregistered session as a protocol violation.
    session_new: Mutex<Option<u64>>,
    /// The session id the reader registered for that reply, taken by `start_session`.
    registered: Mutex<Option<String>>,
    diagnostics: Diagnostics,
}
/// Bounded tail of the engine's stderr kept for start-failure diagnostics.
pub const STDERR_TAIL: usize = 8192;
/// Secret-free facts about an engine process, retained so a failure that closes
/// the transport can be diagnosed afterwards. The stderr tail is bounded and
/// redacted when read ([`redact`]); nothing here is ever sent to a model.
#[derive(Clone, Default)]
pub struct Diagnostics(Arc<Mutex<DiagnosticState>>);
#[derive(Default)]
struct DiagnosticState {
    tail: std::collections::VecDeque<u8>,
    bytes: u64,
    exit: Option<String>,
    exited_unprompted: bool,
    transport_close: Option<&'static str>,
}
/// One read of [`Diagnostics`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagnosticSnapshot {
    /// The last [`STDERR_TAIL`] bytes of stderr, lossily decoded and redacted.
    pub stderr_tail: String,
    /// Every stderr byte the process wrote.
    pub stderr_bytes: u64,
    /// `exit:<code>` or `signal:<number>` once the process was reaped.
    pub exit: Option<String>,
    /// The process exited before the host asked it to stop.
    pub exited_unprompted: bool,
    /// Why the host's ACP transport closed, if it did: `eof`, a protocol
    /// violation the reader refused, a failed write, or a refused authority.
    pub transport_close: Option<&'static str>,
}
impl Diagnostics {
    pub fn snapshot(&self) -> DiagnosticSnapshot {
        let s = self.0.lock().unwrap();
        let (a, b) = s.tail.as_slices();
        DiagnosticSnapshot {
            stderr_tail: redact(&String::from_utf8_lossy(&[a, b].concat())),
            stderr_bytes: s.bytes,
            exit: s.exit.clone(),
            exited_unprompted: s.exited_unprompted,
            transport_close: s.transport_close,
        }
    }
    fn closed(&self, reason: &'static str) {
        let mut s = self.0.lock().unwrap();
        if s.transport_close.is_none() {
            s.transport_close = Some(reason);
        }
    }
    fn stderr(&self, chunk: &[u8]) {
        let mut s = self.0.lock().unwrap();
        s.bytes += chunk.len() as u64;
        s.tail.extend(chunk);
        let excess = s.tail.len().saturating_sub(STDERR_TAIL);
        s.tail.drain(..excess);
    }
}
/// Redacts what could be a credential from engine diagnostics: values after a
/// credential-like key (`token=`, `Authorization: Bearer ...`, `"apiKey":"..."`),
/// known secret prefixes (`sk-`, `ghp_`, JWTs, ...) and any long mixed
/// letter/digit run that is not a UUID. Control characters other than newline
/// and tab become `?`. Paths and ordinary words stay readable.
pub fn redact(text: &str) -> String {
    const KEYS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "authorization",
        "auth",
        "cookie",
        "credential",
        "credentials",
        "bearer",
        "key",
    ];
    fn word(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '=' | '.' | '~')
    }
    fn uuid(t: &str) -> bool {
        let parts: Vec<_> = t.split('-').collect();
        parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
            && parts
                .iter()
                .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
    }
    fn secret_like(t: &str) -> bool {
        let t = t.trim_matches(|c| matches!(c, '.' | '=' | '-' | '_'));
        let lower = t.to_ascii_lowercase();
        let prefixed = [
            "sk-",
            "sk_",
            "ghp_",
            "gho_",
            "ghs_",
            "github_pat_",
            "xox",
            "akia",
            "eyj",
        ]
        .iter()
        .any(|p| lower.starts_with(p) && t.len() >= p.len() + 8);
        let long = t.len() >= 32
            && t.chars().any(|c| c.is_ascii_digit())
            && t.chars().any(|c| c.is_ascii_alphabetic())
            && !uuid(t);
        prefixed || long
    }
    let clean: String = text
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = clean.chars().collect();
    let mut out = String::with_capacity(clean.len());
    let mut i = 0;
    // After a credential-like key, the next value (up to a delimiter) is redacted.
    let mut redact_next = false;
    while i < chars.len() {
        if !word(chars[i]) {
            out.push(chars[i]);
            if chars[i] == '\n' {
                redact_next = false;
            }
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && word(chars[i]) {
            i += 1;
        }
        let token: String = chars[start..i].iter().collect();
        // `key=value` in one token: the key stays; the value is redacted after a
        // credential-like key or when it looks like a secret itself.
        if let Some((key, value)) = token.split_once('=') {
            let keyed = KEYS.iter().any(|k| key.to_ascii_lowercase().ends_with(k));
            out.push_str(if redact_next || secret_like(key) {
                "[redacted]"
            } else {
                key
            });
            out.push('=');
            if value.is_empty() {
                redact_next = keyed;
            } else {
                out.push_str(if keyed || secret_like(value) {
                    "[redacted]"
                } else {
                    value
                });
                redact_next = false;
            }
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let is_key = KEYS.iter().any(|k| lower.ends_with(k)) && token.len() <= 40;
        if redact_next && !is_key || secret_like(&token) {
            out.push_str("[redacted]");
            redact_next = false;
        } else {
            out.push_str(&token);
            redact_next = is_key
                && chars[i..]
                    .iter()
                    .take_while(|c| !word(**c) && **c != '\n')
                    .any(|c| matches!(c, ':' | '='));
            // `Authorization: Bearer <value>`: the scheme word passes the key on.
            if lower == "bearer" || lower == "basic" {
                redact_next = true;
            }
        }
    }
    out
}
/// Prompt content kinds the engine advertised at initialize.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptCapabilities {
    pub image: bool,
    pub embedded_context: bool,
}
/// Ready=0, active=1, uncertain=2. Dropping a prompt never unlocks the session.
pub struct Session {
    id: String,
    state: Arc<AtomicU8>,
    config: Mutex<Value>,
    generation: Arc<AtomicU64>,
}
impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn config_options(&self) -> Value {
        self.config.lock().unwrap().clone()
    }
    /// Observation only: cancellation must still await the exact prompt reply.
    pub fn prompt_active(&self) -> bool {
        self.state.load(Ordering::SeqCst) == 1
    }
}
pub struct Engine {
    kind: crate::environment::EngineKind,
    inner: Arc<Inner>,
    events: AsyncMutex<mpsc::Receiver<Event>>,
    process: JoinHandle<Result<i32>>,
    reader: JoinHandle<()>,
    monitor: JoinHandle<()>,
    stderr: JoinHandle<u64>,
    exit: watch::Receiver<Option<i32>>,
    pid: u32,
}
fn close(inner: &Inner) {
    inner.closed.store(true, Ordering::SeqCst);
    for (_, call) in inner.pending.lock().unwrap().drain() {
        let _ = call.reply.send(Err(Error::Closed));
    }
}
struct SendGuard<'a> {
    inner: &'a Inner,
    armed: bool,
}
impl Drop for SendGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            close(self.inner);
            let _ = self.inner.shutdown.send(true);
        }
    }
}
struct PendingGuard {
    pending: Pending,
    id: u64,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}
struct TurnGuard(Arc<AtomicU8>);
impl Drop for TurnGuard {
    fn drop(&mut self) {
        if matches!(self.0.load(Ordering::SeqCst), 1 | 3) {
            self.0.store(2, Ordering::SeqCst);
        }
    }
}
impl Inner {
    fn bind_codex_mcp_approval(&self, session: &str, params: &mut Value) {
        let mut pending = self.pending.lock().unwrap();
        let prompt = pending
            .values_mut()
            .filter_map(|p| p.prompt.as_mut())
            .find(|p| p.session == session);
        // Only this reader writes the display field; an engine's own copy is dropped.
        if let Some(fields) = params.as_object_mut() {
            fields.remove(MCP_CALL_DISPLAY);
        }
        let Some(prompt) = prompt else { return };
        if let Some(display) = prompt.mcp_display(params) {
            params[MCP_CALL_DISPLAY] = display;
        }
        if let Some(tool) = prompt.take_mcp(params) {
            params["toolCall"]["name"] = Value::String(format!("mcp__cortex__{tool}"));
        }
    }

    async fn send(&self, v: Value) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        let mut guard = SendGuard {
            inner: self,
            armed: true,
        };
        let r = tokio::time::timeout(Duration::from_secs(5), async {
            wire::write_frame(&mut *self.writer.lock().await, &v).await
        })
        .await
        .map_err(|_| {
            self.diagnostics.closed("write_timeout");
            Error::Unknown
        })?;
        guard.armed = false;
        if r.is_err() {
            self.diagnostics.closed("write_failed");
            close(self);
            let _ = self.shutdown.send(true);
        }
        r
    }
    /// Registers the session a `session/new` reply names, in the reader, before
    /// the reply reaches its caller. A duplicate id is left unregistered, which
    /// `start_session` refuses as a protocol error.
    fn register_created(&self, id: u64, reply: &Value) {
        {
            let mut outstanding = self.session_new.lock().unwrap();
            if *outstanding != Some(id) {
                return;
            }
            *outstanding = None;
        }
        let Some(sid) = reply["sessionId"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.contains_key(sid) {
            return;
        }
        sessions.insert(sid.to_owned(), Arc::new(AtomicU8::new(0)));
        self.generations
            .lock()
            .unwrap()
            .insert(sid.to_owned(), Arc::new(AtomicU64::new(0)));
        *self.registered.lock().unwrap() = Some(sid.to_owned());
    }
    async fn send_permission(
        &self,
        id: Value,
        mut outcome: Value,
        state: Arc<AtomicU8>,
        generation: Arc<AtomicU64>,
        expected: u64,
    ) -> Result<()> {
        let mut guard = SendGuard {
            inner: self,
            armed: true,
        };
        let r = tokio::time::timeout(Duration::from_secs(5), async {
            let mut writer = self.writer.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                return Err(Error::Closed);
            }
            if state.load(Ordering::SeqCst) != 1 || generation.load(Ordering::SeqCst) != expected {
                outcome = json!({"outcome":"cancelled"});
            }
            wire::write_frame(
                &mut *writer,
                &json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}),
            )
            .await
        })
        .await
        .map_err(|_| Error::Unknown)?;
        if r.is_ok() {
            guard.armed = false
        }
        r
    }
    async fn call(&self, method: &str, params: Value, deadline: Option<Duration>) -> Result<Value> {
        self.call_observed(method, params, deadline, || {})
            .await
            .map(|(value, _)| value)
    }
    async fn call_observed(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Duration>,
        sent: impl FnOnce(),
    ) -> Result<(Value, bool)> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        if id > 9_007_199_254_740_991 {
            return Err(Error::Busy);
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pending.lock().unwrap();
            if p.len() >= 1024 {
                return Err(Error::Busy);
            }
            let prompt = (method == "session/prompt")
                .then(|| params["sessionId"].as_str())
                .flatten()
                .map(|session| PromptActivity {
                    session: session.to_owned(),
                    notice: None,
                    anonymous_text: None,
                    work: false,
                    mcp_calls: HashMap::new(),
                    mcp_display: HashMap::new(),
                });
            let load_session = (method == "session/load")
                .then(|| params["sessionId"].as_str().map(str::to_owned))
                .flatten();
            p.insert(
                id,
                PendingCall {
                    reply: tx,
                    prompt,
                    load_session,
                },
            );
        }
        let _guard = PendingGuard {
            pending: self.pending.clone(),
            id,
        };
        if method == "session/new" {
            *self.registered.lock().unwrap() = None;
            *self.session_new.lock().unwrap() = Some(id);
        }
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        sent();
        match deadline {
            Some(d) => tokio::time::timeout(d, rx)
                .await
                .map_err(|_| Error::Unknown)?
                .map_err(|_| Error::Closed)?,
            None => rx.await.map_err(|_| Error::Closed)?,
        }
    }
}
impl Engine {
    pub async fn launch(spec: LaunchSpec, policy: Arc<dyn PermissionPolicy>) -> Result<Self> {
        Self::launch_with_model_instructions(spec, policy, None).await
    }
    pub async fn launch_with_model_instructions(
        spec: LaunchSpec,
        policy: Arc<dyn PermissionPolicy>,
        instructions: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::launch_with_model_config(spec, policy, instructions, None).await
    }

    /// The caller supplies the authorized Codex route model before the adapter
    /// builds the App Server request for a new or retained thread.
    pub async fn launch_with_model_config(
        spec: LaunchSpec,
        policy: Arc<dyn PermissionPolicy>,
        instructions: Option<&std::path::Path>,
        codex_model: Option<&str>,
    ) -> Result<Self> {
        policy.authority().await?;
        if codex_model.is_some_and(|model| {
            spec.engine != crate::environment::EngineKind::Codex
                || !crate::environment::valid_codex_model(model)
        }) {
            return Err(crate::environment::invalid(
                "model",
                "invalid_codex_route_model",
            ));
        }
        let mut env = spec.launch_environment()?;
        if instructions.is_some_and(|path| {
            !matches!(
                spec.engine,
                crate::environment::EngineKind::Codex | crate::environment::EngineKind::OpenCode
            ) || !path.is_absolute()
        }) {
            return Err(crate::environment::invalid(
                "model_instructions_file",
                "requires_file_aware_engine_and_absolute_path",
            ));
        }
        // The view is prepared after the launch environment, so it can show the
        // Codex launcher just prepared and the session's instructions file. A view
        // that cannot be prepared refuses before anything is spawned; there is no
        // unconfined retry.
        let confinement = match &spec.confinement {
            Some(request) => {
                let inputs: Vec<std::path::PathBuf> = instructions
                    .map(std::path::Path::to_path_buf)
                    .into_iter()
                    .chain(env.get("CODEX_PATH").map(std::path::PathBuf::from))
                    .collect();
                let confinement = request
                    .confiner
                    .confine(&spec, &env, &inputs)
                    .map_err(|_| Error::Forbidden)?;
                env.extend(confinement.environment().clone());
                Some(confinement)
            }
            None => None,
        };
        let instructions = instructions.map(|path| {
            confinement
                .as_ref()
                .map_or_else(|| path.to_path_buf(), |view| view.view_path(path))
        });
        if let Some(path) = &instructions {
            if spec.engine == crate::environment::EngineKind::OpenCode {
                let base = env.get("OPENCODE_CONFIG_CONTENT").ok_or_else(|| {
                    crate::environment::invalid("opencode_config", "missing_runtime_config")
                })?;
                let content = crate::environment::opencode_config_with_instructions(base, path)?;
                env.insert("OPENCODE_CONFIG_CONTENT".into(), content);
            }
        }
        if spec.engine == crate::environment::EngineKind::Codex
            && (instructions.is_some() || codex_model.is_some())
        {
            env.insert(
                crate::environment::CODEX_CONFIG.into(),
                crate::environment::codex_thread_config_with(instructions.as_deref(), codex_model),
            );
        }
        let mut command = match &confinement {
            Some(view) => {
                let mut command = view.command(&spec.executable, &spec.args);
                command.env_clear().envs(&env);
                command
            }
            None => {
                let mut command =
                    crate::process_scope::launcher_for_engine(&spec.executable, &env)?;
                command.args(&spec.args);
                command
            }
        };
        command.current_dir(&spec.cwd);
        let mut command = Command::from(command);
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().ok_or(Error::Io)?;
        let stdin = child.stdin.take().ok_or(Error::Io)?;
        let stdout = child.stdout.take().ok_or(Error::Io)?;
        let mut stderr = child.stderr.take().ok_or(Error::Io)?;
        let (shutdown, mut stop) = watch::channel(false);
        let (exited, exit) = watch::channel(None);
        let inner = Arc::new(Inner {
            writer: AsyncMutex::new(stdin),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            shutdown,
            sessions: Mutex::new(HashMap::new()),
            creation_unknown: AtomicBool::new(false),
            initialized: AtomicU8::new(0),
            prompt_caps: Mutex::new(Value::Null),
            load_session: AtomicBool::new(false),
            loading: Mutex::new(None),
            generations: Mutex::new(HashMap::new()),
            session_new: Mutex::new(None),
            registered: Mutex::new(None),
            diagnostics: Diagnostics::default(),
        });
        let process_inner = inner.clone();
        let process = tokio::spawn(async move {
            let status = tokio::select! {
                status=child.wait()=>{
                    process_inner.diagnostics.0.lock().unwrap().exited_unprompted=true;
                    status
                },
                _=stop.changed()=>{
                    // A process whose stdout just ended is usually exiting by itself: a
                    // short grace keeps its own exit status for diagnostics.
                    let eof = process_inner.diagnostics.0.lock().unwrap().transport_close==Some("eof");
                    let own = if eof {
                        tokio::time::timeout(Duration::from_millis(250),child.wait()).await.ok()
                    } else {
                        child.try_wait().transpose()
                    };
                    match own {
                        Some(s)=>{
                            process_inner.diagnostics.0.lock().unwrap().exited_unprompted=true;
                            s
                        }
                        None=>{
                            // Only this freshly owned process group; never a caller-supplied PID.
                            unsafe{libc::kill(-(pid as i32),libc::SIGTERM);}
                            match tokio::time::timeout(Duration::from_secs(2),child.wait()).await {
                                Ok(s)=>s,
                                Err(_)=>{unsafe{libc::kill(-(pid as i32),libc::SIGKILL);}child.wait().await}
                            }
                        }
                    }
                }
            }?;
            // Reap the leader before reporting process exit. Kill lingering pipe holders.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            let code = status.code().unwrap_or(-1);
            {
                use std::os::unix::process::ExitStatusExt;
                process_inner.diagnostics.0.lock().unwrap().exit = Some(match status.code() {
                    Some(code) => format!("exit:{code}"),
                    None => format!("signal:{}", status.signal().unwrap_or(0)),
                });
            }
            process_inner.diagnostics.closed("process_exited");
            // Report the exit immediately. The reader still owns any final
            // frames in stdout, including a reply behind buffered updates.
            let _ = exited.send(Some(code));
            Ok(code)
        });
        let stderr_diagnostics = inner.diagnostics.clone();
        let stderr = tokio::spawn(async move {
            let mut count = 0;
            let mut buf = [0; 8192];
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                count += n as u64;
                stderr_diagnostics.stderr(&buf[..n]);
            }
            count
        });
        let monitor_inner = inner.clone();
        let monitor_policy = policy.clone();
        let monitor = tokio::spawn(async move {
            let mut draining = None;
            while !monitor_inner.closed.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if draining.is_some() || monitor_policy.authority().await.is_err() {
                    let pending =
                        monitor_inner
                            .pending
                            .lock()
                            .unwrap()
                            .iter()
                            .find_map(|(id, call)| {
                                call.prompt
                                    .as_ref()
                                    .map(|prompt| (*id, prompt.session.clone()))
                            });
                    if let Some((id, session)) = pending {
                        let (initial_id, started) =
                            *draining.get_or_insert_with(|| (id, tokio::time::Instant::now()));
                        if id == initial_id
                            && started.elapsed() < TERMINAL_PROMPT_GRACE
                            && matches!(
                                tokio::time::timeout_at(
                                    started + TERMINAL_PROMPT_GRACE,
                                    monitor_policy.completed_prompt(&session),
                                )
                                .await,
                                Ok(Ok(true))
                            )
                        {
                            continue;
                        }
                    }
                    monitor_inner.diagnostics.closed("authority_refused");
                    close(&monitor_inner);
                    let _ = monitor_inner.shutdown.send(true);
                    break;
                }
            }
        });
        // Keep one slot for the terminal marker so teardown never waits for a
        // consumer. Data events use the remaining slots in wire order.
        let (events, event_rx) = mpsc::channel(EVENT_QUEUE_CAPACITY + 1);
        let terminal = events
            .clone()
            .reserve_owned()
            .await
            .expect("receiver is alive");
        let reader_inner = inner.clone();
        let mut reader_stop = inner.shutdown.subscribe();
        let kind = spec.engine;
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut permissions = tokio::task::JoinSet::new();
            let mut request_ids = HashSet::new();
            let reason: &'static str = 'read: loop {
                let message = {
                    // A permission decision may finish partway through an
                    // NDJSON frame. Keep that read alive while reaping it.
                    let frame = wire::read_frame(&mut reader);
                    tokio::pin!(frame);
                    loop {
                        tokio::select! {
                            biased;
                            _ = reader_stop.wait_for(|stop| *stop) => break 'read "shutdown",
                            Some(_) = permissions.join_next(), if !permissions.is_empty() => {},
                            msg = &mut frame => break msg,
                        }
                    }
                };
                let mut v = match message {
                    Ok(Some(v)) => v,
                    Ok(None) => break "eof",
                    Err(Error::FrameTooLarge) => break "frame_too_large",
                    Err(_) => break "invalid_frame",
                };
                if v["jsonrpc"] != "2.0" {
                    break "not_jsonrpc_2";
                }
                let event = if let Some(method) = v["method"].as_str() {
                    if let Some(id) = v.get("id") {
                        // Do not approve a repeated engine action, including on another session.
                        let valid_id = id.is_string() || id.as_i64().is_some();
                        if !valid_id
                            || request_ids.len() >= 4096
                            || !request_ids.insert(id.to_string())
                        {
                            break "invalid_or_repeated_request_id";
                        }
                        let sid = v["params"]["sessionId"].as_str().unwrap_or("").to_owned();
                        if let Some(loading) = reader_inner.loading.lock().unwrap().as_mut() {
                            if loading.session == sid {
                                loading.requests += 1;
                            }
                        }
                        for call in reader_inner.pending.lock().unwrap().values_mut() {
                            if let Some(prompt) = &mut call.prompt {
                                if prompt.session == sid {
                                    prompt.work = true;
                                }
                            }
                        }
                        let state = reader_inner.sessions.lock().unwrap().get(&sid).cloned();
                        if method == "session/request_permission"
                            && permissions.len() < 32
                            && state
                                .as_ref()
                                .is_some_and(|s| s.load(Ordering::SeqCst) == 1)
                        {
                            let inner = reader_inner.clone();
                            let policy = policy.clone();
                            let id = id.clone();
                            let mut params = v["params"].clone();
                            if kind == crate::environment::EngineKind::Codex {
                                reader_inner.bind_codex_mcp_approval(&sid, &mut params);
                            }
                            let state = state.unwrap();
                            let generation = reader_inner
                                .generations
                                .lock()
                                .unwrap()
                                .get(&sid)
                                .cloned()
                                .unwrap();
                            let expected = generation.load(Ordering::SeqCst);
                            permissions.spawn(async move {
                                // Core owns manual permission waits and cancellation.
                                let decision = policy.decide(&sid, &id, expected, &params).await;
                                let mut outcome = json!({"outcome":"cancelled"});
                                if state.load(Ordering::SeqCst) == 1
                                    && generation.load(Ordering::SeqCst) == expected
                                {
                                    if let Ok(PermissionDecision::Selected(option)) = decision {
                                        if params["options"].as_array().is_some_and(|opts| {
                                            opts.iter().any(|o| o["optionId"] == option)
                                        }) {
                                            outcome =
                                                json!({"outcome":"selected","optionId":option});
                                        }
                                    }
                                }
                                let _ = inner
                                    .send_permission(id, outcome, state, generation, expected)
                                    .await;
                            });
                        } else {
                            let response = if method == "session/request_permission" {
                                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client request"}})
                            };
                            tokio::select! {
                                biased;
                                _ = reader_stop.wait_for(|stop| *stop) => break "shutdown",
                                result = reader_inner.send(response) => {
                                    if result.is_err() {
                                        break "write_failed";
                                    }
                                }
                            }
                        }
                        continue;
                    } else if method == "session/update" {
                        let sid = v["params"]["sessionId"].as_str().unwrap_or("");
                        if !reader_inner.sessions.lock().unwrap().contains_key(sid) {
                            break "update_for_unknown_session";
                        }
                        // History replayed by `session/load` is observed only.
                        if let Some(loading) = reader_inner.loading.lock().unwrap().as_mut() {
                            if loading.session == sid {
                                loading.updates += 1;
                                continue;
                            }
                        }
                        for call in reader_inner.pending.lock().unwrap().values_mut() {
                            if let Some(prompt) = &mut call.prompt {
                                if prompt.session == sid {
                                    prompt.observe(&v["params"]["update"]);
                                    if kind == crate::environment::EngineKind::Codex {
                                        prompt.observe_mcp(&v["params"]["update"]);
                                        prompt.observe_codex_warning(&v["params"]);
                                    }
                                }
                            }
                        }
                        Event::Update(v["params"].take())
                    } else {
                        Event::UnknownNotification
                    }
                } else {
                    let Some(id) = v["id"].as_u64() else {
                        break "invalid_reply_id";
                    };
                    if v.get("result").is_some() == v.get("error").is_some() {
                        break "malformed_reply";
                    }
                    let call = reader_inner.pending.lock().unwrap().remove(&id);
                    if let Some(call) = call {
                        let result = if let Some(e) = v.get("error") {
                            let mut error = if missing_session(call.load_session.as_deref(), e) {
                                Error::Refused("load_session_not_found")
                            } else {
                                Error::from_rpc(kind, e)
                            };
                            if kind == crate::environment::EngineKind::Claude
                                && matches!(error, Error::Rpc(-32000))
                            {
                                if let Some(prompt) = &call.prompt {
                                    error = Error::PromptAuthenticationRequired {
                                        before_work: prompt.before_work(e),
                                    };
                                }
                            }
                            if let Error::ProviderLimit { before_work, .. } = &mut error {
                                *before_work =
                                    call.prompt.as_ref().is_some_and(|p| p.before_work(e));
                            }
                            Err(error)
                        } else {
                            reader_inner.register_created(id, &v["result"]);
                            let notice =
                                call.prompt.is_some_and(|p| p.anonymous_text == Some(true));
                            Ok((v["result"].clone(), notice))
                        };
                        let _ = call.reply.send(result);
                        continue;
                    }
                    Event::LateOrDuplicateReply
                };
                tokio::select! {
                    biased;
                    _ = reader_stop.wait_for(|stop| *stop) => break "shutdown",
                    sent = events.send(event) => {
                        if sent.is_err() {
                            break "event_receiver_closed";
                        }
                    }
                }
            };
            reader_inner.diagnostics.closed(reason);
            permissions.abort_all();
            while permissions.join_next().await.is_some() {}
            close(&reader_inner);
            let _ = terminal.send(Event::TransportClosed);
            // EOF is not process absence: request supervised termination.
            let _ = reader_inner.shutdown.send(true);
            if reason == "shutdown" {
                // A deliberate stop (an owner pause, a service stop): keep reading and
                // discarding stdout until the process has gone, so the adapter's last
                // writes while it terminates never meet a closed pipe (an unhandled
                // EPIPE in the adapter was recorded as a crash). Bounded by the
                // supervised termination (SIGTERM, then SIGKILL after 2 s).
                let mut sink = [0u8; 8192];
                let drain =
                    async { while matches!(reader.read(&mut sink).await, Ok(n) if n > 0) {} };
                let _ = tokio::time::timeout(TERMINATION_DRAIN, drain).await;
            }
        });
        Ok(Self {
            kind,
            inner,
            events: AsyncMutex::new(event_rx),
            process,
            reader,
            monitor,
            stderr,
            exit,
            pid,
        })
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    /// The process's retained diagnostics. The handle stays readable after
    /// `shutdown`, which completes the stderr tail and exit status.
    pub fn diagnostics(&self) -> Diagnostics {
        self.inner.diagnostics.clone()
    }
    /// Resolves once the engine process has been observed to exit (or never, while it lives).
    pub async fn exited(&self) {
        let mut exit = self.exit.clone();
        while exit.borrow_and_update().is_none() {
            if exit.changed().await.is_err() {
                break;
            }
        }
    }
    pub fn observation(&self) -> ProcessObservation {
        if self.exit.borrow().is_some() {
            ProcessObservation::ConfirmedExited
        } else if self.inner.closed.load(Ordering::SeqCst) {
            ProcessObservation::Unknown
        } else {
            ProcessObservation::Alive
        }
    }
    pub async fn initialize(&self, deadline: Duration) -> Result<Value> {
        self.inner
            .initialized
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| Error::Busy)?;
        let r = self
            .inner
            .call(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities": if self.kind == crate::environment::EngineKind::Codex {
                    json!({"session":{"notices":{}}})
                } else { json!({}) }}),
                Some(deadline),
            )
            .await?;
        if r["protocolVersion"] != 1 {
            return Err(Error::Protocol);
        }
        *self.inner.prompt_caps.lock().unwrap() =
            r["agentCapabilities"]["promptCapabilities"].clone();
        self.inner.load_session.store(
            r["agentCapabilities"]["loadSession"] == true,
            Ordering::SeqCst,
        );
        self.inner.initialized.store(2, Ordering::SeqCst);
        Ok(r)
    }
    /// `agentCapabilities.promptCapabilities` observed at initialize. An absent
    /// field is all-false per ACP: text and resource_link only.
    pub fn prompt_capabilities(&self) -> PromptCapabilities {
        let v = self.inner.prompt_caps.lock().unwrap();
        PromptCapabilities {
            image: v["image"] == true,
            embedded_context: v["embeddedContext"] == true,
        }
    }
    /// Whether this engine process advertised `agentCapabilities.loadSession` at
    /// `initialize`. Absent or false is unsupported; it is never assumed per engine.
    pub fn supports_load_session(&self) -> bool {
        self.inner.load_session.load(Ordering::SeqCst)
    }
    /// Reattach an engine session saved by an earlier process (`session/load`). The
    /// caller supplies the same `cwd`, fresh relay entries and the same trusted
    /// `_meta` it would give `session/new`; nothing of the earlier process's tools
    /// survives. The engine replays its history as `session/update` notifications
    /// before replying; the reader counts and drops them (see [`Replay`]), so nothing
    /// replayed reaches the event stream, the policy or a tool. A definite engine
    /// refusal (`Error::Rpc`) leaves this process usable for `start_session`; any
    /// other failure leaves the outcome unknown and the process must be discarded.
    pub async fn load_session_with_meta(
        &self,
        session_id: &str,
        cwd: &std::path::Path,
        servers: Vec<crate::broker::RelayEntry>,
        meta: Option<Value>,
        deadline: Duration,
    ) -> Result<(Session, Replay)> {
        if self.inner.initialized.load(Ordering::SeqCst) != 2 || !self.supports_load_session() {
            return Err(Error::Busy);
        }
        if !cwd.is_absolute() || session_id.is_empty() || session_id.chars().count() > 512 {
            return Err(Error::Invalid);
        }
        let mut names = HashSet::new();
        for entry in &servers {
            let value = serde_json::to_value(entry).map_err(|_| Error::Invalid)?;
            if !names.insert(value["name"].as_str().unwrap_or("").to_owned()) {
                return Err(Error::Invalid);
            }
        }
        let mut params = json!({"sessionId":session_id,"cwd":cwd,"mcpServers":servers});
        if let Some(meta) = meta {
            if !meta.is_object() {
                return Err(Error::Invalid);
            }
            params["_meta"] = meta;
        }
        if self.inner.creation_unknown.swap(true, Ordering::SeqCst) {
            return Err(Error::Busy);
        }
        // Register before the request: the history arrives ahead of the reply. State 2
        // (not ready) means no permission request for it is ever put to the policy.
        let state = Arc::new(AtomicU8::new(2));
        let generation = Arc::new(AtomicU64::new(0));
        {
            let mut sessions = self.inner.sessions.lock().unwrap();
            if sessions.contains_key(session_id) {
                self.inner.creation_unknown.store(false, Ordering::SeqCst);
                return Err(Error::Protocol);
            }
            sessions.insert(session_id.to_owned(), state.clone());
        }
        self.inner
            .generations
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), generation.clone());
        *self.inner.loading.lock().unwrap() = Some(Loading {
            session: session_id.to_owned(),
            ..Loading::default()
        });
        let reply = self
            .inner
            .call("session/load", params, Some(deadline))
            .await;
        let replay = self
            .inner
            .loading
            .lock()
            .unwrap()
            .take()
            .map(|l| Replay {
                updates: l.updates,
                requests: l.requests,
            })
            .unwrap_or_default();
        match reply {
            Ok(r) => {
                // ACP load usually omits the id. If an adapter returns one,
                // never associate a different history with the requested id.
                if r.get("sessionId").is_some_and(|id| id != session_id) {
                    return Err(Error::Refused("load_session_id_mismatch"));
                }
                state.store(0, Ordering::SeqCst);
                self.inner.creation_unknown.store(false, Ordering::SeqCst);
                Ok((
                    Session {
                        id: session_id.to_owned(),
                        state,
                        config: Mutex::new(r.get("configOptions").cloned().unwrap_or(json!([]))),
                        generation,
                    },
                    replay,
                ))
            }
            Err(error) => {
                if matches!(
                    error,
                    Error::Rpc(_) | Error::Refused("load_session_not_found")
                ) {
                    // Answered with a refusal: nothing was loaded and the process is
                    // as it was. Forget the id so `session/new` starts clean.
                    self.inner.sessions.lock().unwrap().remove(session_id);
                    self.inner.generations.lock().unwrap().remove(session_id);
                    self.inner.creation_unknown.store(false, Ordering::SeqCst);
                }
                Err(error)
            }
        }
    }
    /// Only secret-free relay MCP entries are accepted; credentials stay in broker memory.
    pub async fn start_session(
        &self,
        cwd: &std::path::Path,
        servers: Vec<crate::broker::RelayEntry>,
        deadline: Duration,
    ) -> Result<Session> {
        self.start_session_with_meta(cwd, servers, None, deadline)
            .await
    }
    /// Metadata is produced only by the trusted, version-qualified instruction adapter.
    pub async fn start_session_with_meta(
        &self,
        cwd: &std::path::Path,
        servers: Vec<crate::broker::RelayEntry>,
        meta: Option<Value>,
        deadline: Duration,
    ) -> Result<Session> {
        if self.inner.initialized.load(Ordering::SeqCst) != 2 {
            return Err(Error::Busy);
        }
        if !cwd.is_absolute() {
            return Err(Error::Invalid);
        }
        let mut names = HashSet::new();
        for entry in &servers {
            let value = serde_json::to_value(entry).map_err(|_| Error::Invalid)?;
            if !names.insert(value["name"].as_str().unwrap_or("").to_owned()) {
                return Err(Error::Invalid);
            }
        }
        let mut params = json!({"cwd":cwd,"mcpServers":servers});
        if let Some(meta) = meta {
            if !meta.is_object() {
                return Err(Error::Invalid);
            }
            params["_meta"] = meta;
        }
        if self.inner.creation_unknown.swap(true, Ordering::SeqCst) {
            return Err(Error::Busy);
        }
        let r = self
            .inner
            .call("session/new", params, Some(deadline))
            .await?;
        let id = r["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Protocol)?
            .to_owned();
        // The reader registered exactly this new id before delivering the reply
        // (`register_created`); an id it had seen before was left unregistered.
        if self.inner.registered.lock().unwrap().take().as_deref() != Some(id.as_str()) {
            return Err(Error::Protocol);
        }
        let state = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(Error::Protocol)?;
        let generation = self
            .inner
            .generations
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(Error::Protocol)?;
        self.inner.creation_unknown.store(false, Ordering::SeqCst);
        Ok(Session {
            id,
            state,
            config: Mutex::new(r.get("configOptions").cloned().unwrap_or(json!([]))),
            generation,
        })
    }
    fn owns(&self, s: &Session) -> bool {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(&s.id)
            .is_some_and(|state| Arc::ptr_eq(state, &s.state))
    }
    /// No model-turn timeout and no replay. A dropped future poisons the session.
    pub async fn prompt(&self, s: &Session, text: &str) -> Result<Value> {
        self.prompt_content(s, vec![json!({"type":"text","text":text})])
            .await
    }
    /// Content is prepared by the trusted host from verified stored input bytes.
    pub async fn prompt_content(&self, s: &Session, blocks: Vec<Value>) -> Result<Value> {
        self.prompt_content_observed(s, blocks, || {}).await
    }
    /// Call `sent` once after a complete outbound prompt frame is written and flushed,
    /// before awaiting its response. Validation, busy sessions and failed sends do
    /// not invoke the observer.
    pub async fn prompt_content_observed(
        &self,
        s: &Session,
        blocks: Vec<Value>,
        sent: impl FnOnce(),
    ) -> Result<Value> {
        self.prompt_content_with_notice(s, blocks, sent)
            .await
            .map(|(value, _)| value)
    }

    /// The second return value describes an exact legacy display warning in
    /// this outstanding prompt's session. It never authenticates its meaning.
    pub async fn prompt_content_with_notice(
        &self,
        s: &Session,
        blocks: Vec<Value>,
        sent: impl FnOnce(),
    ) -> Result<(Value, bool)> {
        if blocks.is_empty()
            || blocks
                .iter()
                .any(|b| !matches!(b["type"].as_str(), Some("text" | "image" | "resource")))
        {
            return Err(Error::Invalid);
        }
        if !self.owns(s) {
            return Err(Error::Forbidden);
        }
        s.state
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| Error::Busy)?;
        s.generation.fetch_add(1, Ordering::SeqCst);
        let _guard = TurnGuard(s.state.clone());
        let (r, notice) = self
            .inner
            .call_observed(
                "session/prompt",
                json!({"sessionId":s.id,"prompt":blocks}),
                None,
                sent,
            )
            .await?;
        if !matches!(
            r["stopReason"].as_str(),
            Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal" | "cancelled")
        ) {
            return Err(Error::Protocol);
        }
        let still_current = s.state.swap(0, Ordering::SeqCst) == 1;
        Ok((r, notice && still_current))
    }
    pub async fn cancel(&self, s: &Session) -> Result<()> {
        if !self.owns(s) {
            return Err(Error::Forbidden);
        }
        // Invalidate outstanding approvals immediately. Only a prompt reply restores ready.
        s.generation.fetch_add(1, Ordering::SeqCst);
        s.state.store(2, Ordering::SeqCst);
        self.inner
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":s.id}}))
            .await
    }
    /// Configure only an actually observed option/value and confirm the returned state.
    /// A route parameter named by category (`thought_level`/`effort`) is sent under
    /// the session's one advertised `thought_level` option id (codex-acp
    /// `reasoning_effort`, claude-agent-acp `effort`), as Python's option mappings do.
    /// A timeout, partial response or dropped call leaves the session unusable.
    pub async fn configure(
        &self,
        s: &Session,
        option: &str,
        value: &str,
        deadline: Duration,
    ) -> Result<Value> {
        if !self.owns(s) {
            return Err(Error::Forbidden);
        }
        let observed = s.config_options();
        let option = advertised_option(&observed, option).ok_or(Error::Invalid)?;
        let option = option.as_str();
        fn supports(options: &Value, option: &str, value: &str) -> bool {
            options.as_array().is_some_and(|a| {
                a.iter().any(|o| {
                    o["id"] == option
                        && o["options"].as_array().is_some_and(|a| {
                            a.iter().any(|v| {
                                v["value"] == value
                                    || v["options"]
                                        .as_array()
                                        .is_some_and(|a| a.iter().any(|v| v["value"] == value))
                            })
                        })
                })
            })
        }
        if !supports(&observed, option, value) {
            return Err(Error::Invalid);
        }
        s.state
            .compare_exchange(0, 3, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| Error::Busy)?;
        s.generation.fetch_add(1, Ordering::SeqCst);
        let _guard = TurnGuard(s.state.clone());
        let r = self
            .inner
            .call(
                "session/set_config_option",
                json!({"sessionId":s.id,"configId":option,"value":value}),
                Some(deadline),
            )
            .await?;
        if !r["configOptions"].as_array().is_some_and(|a| {
            a.iter()
                .any(|o| o["id"] == option && o["currentValue"] == value)
        }) {
            return Err(Error::Protocol);
        }
        *s.config.lock().unwrap() = r["configOptions"].clone();
        s.state.store(0, Ordering::SeqCst);
        Ok(r)
    }
    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }
    /// Drain a bounded snapshot after a reply. Notifications preceding that
    /// reply were queued by the same reader before resolving its request.
    pub async fn drain_events(&self) -> Vec<Event> {
        let mut queue = self.events.lock().await;
        let count = queue.len();
        (0..count).filter_map(|_| queue.try_recv().ok()).collect()
    }
    /// Ask for the supervised termination of the engine process (SIGTERM, then SIGKILL)
    /// without consuming the handle: pending calls fail as closed. `exited` resolves
    /// once the process is gone; `shutdown` later still collects it.
    pub fn terminate(&self) {
        self.inner.diagnostics.closed("runtime_termination");
        close(&self.inner);
        let _ = self.inner.shutdown.send(true);
    }
    pub async fn shutdown(mut self) -> Result<i32> {
        self.inner.diagnostics.closed("host_shutdown");
        close(&self.inner);
        let _ = self.inner.shutdown.send(true);
        let result = (&mut self.process).await.map_err(|_| Error::Io)?;
        self.monitor.abort();
        let _ = (&mut self.monitor).await;
        (&mut self.reader).await.map_err(|_| Error::Io)?;
        (&mut self.stderr).await.map_err(|_| Error::Io)?;
        result
    }
}
/// The advertised config id for a route parameter: an exact advertised id, else
/// the unique advertised `thought_level` option for an effort parameter. Never invented.
fn advertised_option(options: &Value, parameter: &str) -> Option<String> {
    let options = options.as_array()?;
    if options.iter().any(|o| o["id"] == parameter) {
        return Some(parameter.to_owned());
    }
    if !matches!(parameter, "thought_level" | "effort") {
        return None;
    }
    let mut effort = options
        .iter()
        .filter(|o| o["category"] == "thought_level" && o["type"] == "select");
    match (effort.next(), effort.next()) {
        (Some(o), None) => o["id"].as_str().map(str::to_owned),
        _ => None,
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        close(&self.inner);
        let _ = self.inner.shutdown.send(true);
    }
}
impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

#[cfg(test)]
mod mcp_permission_tests {
    use super::PromptActivity;
    use serde_json::json;

    fn prompt() -> PromptActivity {
        PromptActivity {
            session: "session-a".to_owned(),
            notice: None,
            anonymous_text: None,
            work: false,
            mcp_calls: Default::default(),
            mcp_display: Default::default(),
        }
    }

    fn start(id: &str, server: &str, tool: &str) -> serde_json::Value {
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "status": "in_progress",
            "_meta": {"is_mcp_tool_call": true},
            "rawInput": {"server": server, "tool": tool, "arguments": {"x": 1}}
        })
    }

    fn approval(id: &str) -> serde_json::Value {
        json!({
            "_meta": {"is_mcp_tool_approval": true},
            "toolCall": {"toolCallId": id, "kind": "execute", "status": "pending"}
        })
    }

    #[test]
    fn correlated_mcp_approval_consumes_exact_live_call() {
        let mut p = prompt();
        p.observe_mcp(&start("call-a", "cortex", "steer_worker"));
        assert_eq!(
            p.take_mcp(&approval("call-a")).as_deref(),
            Some("steer_worker")
        );
        p.observe_mcp(&start("call-a", "cortex", "steer_worker"));
        assert_eq!(p.take_mcp(&approval("call-a")), None);
    }

    #[test]
    fn stale_terminal_and_duplicate_starts_are_rejected() {
        let mut p = prompt();
        p.observe_mcp(&start("call-a", "cortex", "steer_worker"));
        p.observe_mcp(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "call-a", "status": "completed"
        }));
        assert_eq!(p.take_mcp(&approval("call-a")), None);
        p.observe_mcp(&start("call-b", "cortex", "steer_worker"));
        p.observe_mcp(&start("call-b", "cortex", "steer_worker"));
        assert_eq!(p.take_mcp(&approval("call-b")), None);
    }

    /// A correlated approval of any server carries the started call's server, tool
    /// and bounded, redacted arguments for the owner card; a finished call or a
    /// non-MCP item carries nothing.
    #[test]
    fn started_mcp_calls_are_kept_for_display_only() {
        let mut p = prompt();
        p.observe_mcp(&start("call-a", "playwright", "browser_navigate"));
        assert_eq!(
            p.mcp_display(&approval("call-a")),
            Some(json!({"server":"playwright","tool":"browser_navigate","arguments":"{\"x\":1}"}))
        );
        // Display never binds a tool identity for another server.
        assert_eq!(p.take_mcp(&approval("call-a")), None);
        let mut long = start("call-b", "cortex", "command_run");
        long["rawInput"]["arguments"] = json!({"argv":["echo", "y".repeat(5000)]});
        p.observe_mcp(&long);
        let shown = p.mcp_display(&approval("call-b")).unwrap();
        let args = shown["arguments"].as_str().unwrap();
        assert_eq!(args.chars().count(), super::MCP_DISPLAY_ARGUMENTS + 1);
        assert!(args.ends_with('…'));
        p.observe_mcp(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "call-b", "status": "completed"
        }));
        assert_eq!(p.mcp_display(&approval("call-b")), None);
        let mut plain = approval("call-a");
        plain["_meta"] = json!({});
        assert_eq!(p.mcp_display(&plain), None);
    }

    #[test]
    fn foreign_server_and_native_execute_never_correlate() {
        let mut p = prompt();
        p.observe_mcp(&start("call-a", "other", "steer_worker"));
        p.observe_mcp(&start("call-a", "cortex", "steer_worker"));
        assert_eq!(p.take_mcp(&approval("call-a")), None);
        p.observe_mcp(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "call-b", "kind": "execute",
            "status": "in_progress", "rawInput": {"command": "echo hi"}
        }));
        assert_eq!(p.take_mcp(&approval("call-b")), None);
        p.observe_mcp(&start("call-c", "cortex", "steer_worker"));
        let mut unrelated = approval("call-c");
        unrelated["toolCall"]["rawInput"] = json!({"command":"pwd"});
        assert_eq!(p.take_mcp(&unrelated), None);
        assert_eq!(prompt().take_mcp(&approval("call-c")), None);
    }
}

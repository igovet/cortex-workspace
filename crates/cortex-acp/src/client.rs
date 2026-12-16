//! Outgoing ACP client over a child process's stdio (NDJSON JSON-RPC 2.0).
use crate::error::{AcpError, Result};
use crate::events::{AcpEvent, StopReason};
use crate::launch::{EngineKind, LaunchSpec};
use crate::permission;
use crate::protocol::{self, advertised_option, Incoming};
use crate::session::{new_session_params, SessionConfig, SessionId};
use crate::wire::{read_frame, write_frame, MAX_FRAME};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

/// Capacity of the event channel. The consumer must drain events while a
/// request (notably `prompt`) is in flight, otherwise the reader back-pressures.
pub const EVENT_CAPACITY: usize = 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

type Reply = std::result::Result<Value, AcpError>;

struct Inner {
    writer: AsyncMutex<ChildStdin>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    closed: AtomicBool,
    next_id: AtomicU64,
    config: Mutex<HashMap<String, Value>>,
    stderr: Mutex<VecDeque<String>>,
}

impl Inner {
    async fn send(&self, v: &Value) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::Closed);
        }
        let mut w = self.writer.lock().await;
        tokio::time::timeout(Duration::from_secs(10), write_frame(&mut *w, v))
            .await
            .map_err(|_| AcpError::Timeout)?
    }

    fn fail_all(&self, make: impl Fn() -> AcpError) {
        self.closed.store(true, Ordering::SeqCst);
        let drained: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(make()));
        }
    }
}

pub struct AcpClient {
    inner: Arc<Inner>,
    engine: EngineKind,
    pid: Option<u32>,
    child: AsyncMutex<Option<Child>>,
    down: AtomicBool,
    timeout: Duration,
    capabilities: Mutex<Value>,
}

impl AcpClient {
    /// Spawn the engine in its own process group and start the reader.
    pub async fn launch(spec: LaunchSpec) -> Result<(AcpClient, mpsc::Receiver<AcpEvent>)> {
        let (exe, args) = spec
            .argv
            .split_first()
            .ok_or_else(|| AcpError::Invalid("empty argv".into()))?;
        if spec.argv.iter().any(|a| a.contains('\0')) {
            return Err(AcpError::Invalid("argv contains NUL".into()));
        }
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(AcpError::Spawn)?;
        let pid = child.id();
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let inner = Arc::new(Inner {
            writer: AsyncMutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            config: Mutex::new(HashMap::new()),
            stderr: Mutex::new(VecDeque::new()),
        });
        let (tx, rx) = mpsc::channel(EVENT_CAPACITY);
        tokio::spawn(reader_loop(inner.clone(), stdout, tx));
        tokio::spawn(stderr_loop(inner.clone(), stderr));
        Ok((
            AcpClient {
                inner,
                engine: spec.engine,
                pid,
                child: AsyncMutex::new(Some(child)),
                down: AtomicBool::new(false),
                timeout: DEFAULT_TIMEOUT,
                capabilities: Mutex::new(Value::Null),
            },
            rx,
        ))
    }

    /// Timeout for `initialize`, `session/new` and `session/set_config_option`.
    pub fn set_request_timeout(&mut self, t: Duration) {
        self.timeout = t;
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Last lines the engine wrote to stderr (diagnostics only).
    pub fn stderr_tail(&self) -> Vec<String> {
        self.inner.stderr.lock().unwrap().iter().cloned().collect()
    }

    /// `agentCapabilities` from `initialize`.
    pub fn agent_capabilities(&self) -> Value {
        self.capabilities.lock().unwrap().clone()
    }

    async fn call(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.inner.pending.lock().unwrap();
            if self.inner.closed.load(Ordering::SeqCst) {
                return Err(AcpError::Closed);
            }
            p.insert(id, tx);
        }
        let frame = protocol::request(id, method, params);
        if let Err(e) = self.inner.send(&frame).await {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let reply = match timeout {
            Some(t) => match tokio::time::timeout(t, rx).await {
                Ok(r) => r,
                Err(_) => {
                    self.inner.pending.lock().unwrap().remove(&id);
                    return Err(AcpError::Timeout);
                }
            },
            None => rx.await,
        };
        reply.map_err(|_| AcpError::Closed)?
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.inner
            .send(&protocol::notification(method, params))
            .await
    }

    pub async fn initialize(&self) -> Result<Value> {
        let r = self
            .call(
                "initialize",
                protocol::initialize_params(self.engine),
                Some(self.timeout),
            )
            .await?;
        protocol::check_initialize(&r)?;
        *self.capabilities.lock().unwrap() = r["agentCapabilities"].clone();
        Ok(r)
    }

    /// Open a session and apply `cfg.model` / `cfg.effort` through the advertised
    /// `configOptions`. For Codex/OpenCode call `LaunchSpec::apply_session` before
    /// launching so the instructions file and config are in place.
    pub async fn new_session(&self, cfg: &SessionConfig) -> Result<SessionId> {
        let r = self
            .call(
                "session/new",
                new_session_params(self.engine, cfg),
                Some(self.timeout),
            )
            .await?;
        let (id, options) = protocol::parse_new_session(&r)?;
        self.inner.config.lock().unwrap().insert(id.clone(), options);
        let sid = SessionId(id);
        if let Some(model) = &cfg.model {
            let advertised = self.config_options(&sid);
            if advertised_option(&advertised, "model").is_some() {
                self.set_config_option(&sid, "model", model).await?;
            } else if self.engine != EngineKind::CodexAcp {
                return Err(AcpError::Unsupported("engine advertises no model option".into()));
            } // Codex already received the model through CODEX_CONFIG.
        }
        if let Some(effort) = &cfg.effort {
            self.set_config_option(&sid, "effort", effort).await?;
        }
        Ok(sid)
    }

    /// Last observed `configOptions` of a session.
    pub fn config_options(&self, session: &SessionId) -> Value {
        self.inner
            .config
            .lock()
            .unwrap()
            .get(session.as_str())
            .cloned()
            .unwrap_or(json!([]))
    }

    /// Set an advertised option to an advertised value. `effort`/`thought_level`
    /// resolve to the session's single `thought_level` select option.
    pub async fn set_config_option(
        &self,
        session: &SessionId,
        option: &str,
        value: &str,
    ) -> Result<Value> {
        let observed = self.config_options(session);
        let id = advertised_option(&observed, option)
            .ok_or_else(|| AcpError::Unsupported(format!("option {option} not advertised")))?;
        let value = &protocol::resolve_value(&observed, &id, value)
            .ok_or_else(|| AcpError::NotOffered { option: id.clone(), value: value.to_string() })?;
        let r = self
            .call(
                "session/set_config_option",
                protocol::set_config_params(session.as_str(), &id, value),
                Some(self.timeout),
            )
            .await?;
        protocol::check_option_confirmed(&r, &id, value)?;
        self.inner
            .config
            .lock()
            .unwrap()
            .insert(session.0.clone(), r["configOptions"].clone());
        Ok(r)
    }

    /// Run one turn. Updates stream on the event channel until this returns.
    pub async fn prompt(&self, session: &SessionId, text: &str) -> Result<StopReason> {
        let r = self
            .call(
                "session/prompt",
                protocol::prompt_params(session.as_str(), text),
                None,
            )
            .await?;
        protocol::parse_prompt_result(&r)
    }

    pub async fn cancel(&self, session: &SessionId) -> Result<()> {
        self.notify("session/cancel", protocol::cancel_params(session.as_str()))
            .await
    }

    /// Terminate the engine's process group: SIGTERM, then SIGKILL after 2s.
    pub async fn shutdown(&self) {
        if self.down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.fail_all(|| AcpError::Closed);
        let mut guard = self.child.lock().await;
        let Some(mut child) = guard.take() else { return };
        if let Some(pid) = self.pid {
            unsafe { libc::killpg(pid as i32, libc::SIGTERM) };
        }
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            if let Some(pid) = self.pid {
                unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
            }
            let _ = child.wait().await;
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if !self.down.load(Ordering::SeqCst) {
            if let Some(pid) = self.pid {
                unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
            }
        }
    }
}

async fn stderr_loop(inner: Arc<Inner>, stderr: tokio::process::ChildStderr) {
    use tokio::io::AsyncBufReadExt;
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut q = inner.stderr.lock().unwrap();
        if q.len() >= 50 {
            q.pop_front();
        }
        q.push_back(line.chars().take(2000).collect());
    }
}

async fn reader_loop(inner: Arc<Inner>, stdout: tokio::process::ChildStdout, tx: mpsc::Sender<AcpEvent>) {
    let mut r = BufReader::new(stdout);
    let mut seen: HashSet<String> = HashSet::new();
    let reason: String = loop {
        let v = match read_frame(&mut r, MAX_FRAME).await {
            Ok(Some(v)) => v,
            Ok(None) => break "eof".into(),
            Err(AcpError::FrameTooLarge) => break "frame_too_large".into(),
            Err(e) => break format!("invalid_frame: {e}"),
        };
        match protocol::classify(v) {
            Err(why) => break why.into(),
            Ok(Incoming::Request { id, method, params }) => {
                if seen.len() >= 4096 || !seen.insert(id.to_string()) {
                    break "invalid_or_repeated_request_id".into();
                }
                let response = if method == "session/request_permission" {
                    let decision = permission::decide(&params);
                    let ev = AcpEvent::Permission {
                        session: SessionId(params["sessionId"].as_str().unwrap_or("").into()),
                        tool: permission::tool_name(&params).map(str::to_owned),
                        allowed: matches!(decision, permission::Decision::Allow(_)),
                    };
                    let _ = tx.send(ev).await;
                    protocol::result_response(&id, permission::result_for(&decision))
                } else {
                    protocol::error_response(&id, -32601, "Unsupported client request")
                };
                if inner.send(&response).await.is_err() {
                    break "write_failed".into();
                }
            }
            Ok(Incoming::Notification { method, mut params }) => {
                let ev = if method == "session/update" {
                    AcpEvent::Update {
                        session: SessionId(params["sessionId"].as_str().unwrap_or("").into()),
                        update: params["update"].take(),
                    }
                } else {
                    AcpEvent::Notice { method, params }
                };
                // A dropped receiver only discards events; replies keep flowing.
                let _ = tx.send(ev).await;
            }
            Ok(Incoming::Reply { id, result }) => {
                let waiter = inner.pending.lock().unwrap().remove(&id);
                if let Some(t) = waiter {
                    let _ = t.send(result.map_err(|(code, message, data)| AcpError::Rpc {
                        code,
                        message,
                        data,
                    }));
                }
            }
        }
    };
    let proto = reason != "eof";
    inner.fail_all(|| {
        if proto {
            AcpError::Protocol(reason.clone())
        } else {
            AcpError::Closed
        }
    });
    let _ = tx.send(AcpEvent::Closed { reason }).await;
}

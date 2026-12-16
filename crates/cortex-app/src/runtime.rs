//! Application port to an agent engine. The ACP adapter lives in `acp_runtime`; tests use scripted fakes.
use cortex_domain::Route;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Coordinator,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    Cancelled,
    Refusal,
    MaxTokens,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct SessionRequest {
    /// Unique per session; names the instruction dir and the transcript.
    pub session_id: String,
    pub route: Route,
    pub role: SessionRole,
    /// `orchestrator` or `worker-<profile>`.
    pub profile: String,
    /// `planning` | `execution` | `review` | ...
    pub stage: String,
    pub system_prompt: String,
    /// Environment of the `cortex` MCP server entry (channel identity).
    pub mcp_env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct RuntimeError(pub String);

pub trait AgentRuntime: Send + Sync {
    fn open_session(&self, req: SessionRequest) -> BoxFuture<'_, Result<Box<dyn AgentSession>, RuntimeError>>;
}

/// Event callback: receives the raw `session/update` payload (or a synthetic `{"sessionUpdate":"permission",..}`).
pub type OnEvent<'a> = &'a mut (dyn FnMut(Value) + Send);

pub trait AgentSession: Send + Sync {
    /// Runs one turn; events stream to `on_event` until it returns.
    fn prompt<'a>(&'a self, text: &'a str, on_event: OnEvent<'a>) -> BoxFuture<'a, Result<StopReason, RuntimeError>>;
    /// Asks the engine to stop the running turn (callable while `prompt` is in flight).
    fn cancel(&self) -> BoxFuture<'_, ()>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

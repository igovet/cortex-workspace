//! Outgoing Agent Client Protocol client (hand-written, NDJSON JSON-RPC over child stdio).
pub mod client;
pub mod error;
pub mod events;
pub mod launch;
pub mod permission;
pub mod protocol;
pub mod session;
pub mod wire;

pub use client::AcpClient;
pub use error::{AcpError, Result};
pub use events::{AcpEvent, StopReason, ToolCallInfo};
pub use launch::{EngineKind, LaunchSpec};
pub use session::{McpServerEntry, SessionConfig, SessionId};

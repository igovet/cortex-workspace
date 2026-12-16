//! cortex-app: application layer. Use cases (project/task/settings services), the instruction
//! composer, the `AgentRuntime` port with its ACP adapter, and the per-task orchestrator.
//! Business rules live in `cortex-domain` aggregates; this crate only orchestrates them through ports.
pub mod acp_runtime;
pub mod app;
pub mod brief;
pub mod composer;
pub mod error;
pub mod notify;
pub mod orchestrator;
pub mod runtime;
pub mod services;
pub mod store;
pub mod unusable;
pub mod view;

#[cfg(test)]
pub(crate) mod testing;

pub use acp_runtime::{AcpRuntime, AcpRuntimeConfig, LaunchResolution};
pub use runtime::RuntimeError;
pub use app::{App, AppConfig};
pub use error::{AppError, AppResult};
pub use notify::Notifier;
pub use orchestrator::{Orchestrator, OrchestratorConfig};
pub use runtime::{AgentRuntime, AgentSession, SessionRequest, SessionRole, StopReason};
pub use services::{ProjectService, SendOutcome, SettingsService, TaskService};
pub use store::Store;
pub use unusable::UnusableRoutes;
pub use view::TaskView;

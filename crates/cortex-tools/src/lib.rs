//! cortex-tools: application services behind the MCP tool channel.
//!
//! * [`env`]: the environment contract shared with the orchestrator (`mcp_env`, `ENV_*`).
//! * [`tools::CortexTools`]: the `cortex_mcp::ToolHandler`; use cases orchestrating domain aggregates through ports.
//! * [`run_mcp_from_env`]: the `mcp` process entry (authenticate channel, select catalogue, serve stdio).
pub mod entry;
pub mod env;
mod exec;
mod paths;
pub mod tools;
mod util;

pub use entry::{run_mcp, run_mcp_from_env, EXIT_AUTH, EXIT_SETUP};
pub use env::{mcp_env, EnvError, McpEnv, ENV_CHANNEL_ID, ENV_CHANNEL_SECRET, ENV_HOME, ENV_PROJECT_ID, ENV_RESOURCES, ENV_TASK_ID};
pub use tools::{is_implemented_tool, CortexTools, Ports, ToolConfig};

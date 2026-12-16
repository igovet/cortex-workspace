//! Standalone MCP stdio server (used by the integration tests; the desktop app embeds the same entry via `mcp` argv).
fn main() {
    std::process::exit(cortex_tools::run_mcp_from_env());
}

//! Cortex Workspace desktop UI (Slint). Presentation layer only:
//! `view_model` (Backend port + DTOs) -> `presenter` (pure) -> `ui_bridge` (Slint glue).

pub mod fake_backend;
pub mod presenter;
pub mod screenshot;
pub mod strings;
pub mod ui_bridge;
pub mod view_model;

slint::include_modules!();

/// `cortex-desktop mcp`: the MCP stdio channel server. Wired to the application layer later.
pub fn run_mcp() -> ! {
    eprintln!("cortex-desktop mcp: not wired yet");
    std::process::exit(2);
}

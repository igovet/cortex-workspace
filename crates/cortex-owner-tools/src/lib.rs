//! Owner and development tools for the Cortex Workspace service: the read-only
//! `task-timings` and `dev-draft-status` store readers, `config` (the native settings API on stdin and
//! stdout), `setup` (the native automatic first-run pass), the owner setup
//! commands (`status`, `init-storage`, `install-engine`, ...) and the owner
//! `uninstall` / `clone-dev-settings` / `project-stores` maintenance commands. Stores open only
//! through cortex-core's non-initializing `LiveReadOnly` mode.
pub mod adapters;
pub mod automatic;
pub mod config;
mod dev_draft_status;
pub mod dev_tools;
pub mod owner_tools;
pub mod pretty_json;
pub mod project_stores;
pub mod py;
pub mod pyjson;
pub mod registry;
pub mod setup;
pub mod setup_commands;
pub mod startup;
pub mod task_timings;

/// The subcommands, in the order `--help` lists them.
pub const COMMANDS: [&str; 4] = ["task-timings", "dev-draft-status", "config", "setup"];

/// Run one subcommand: `(stdout, exit code)`, or `None` for an unknown name.
pub fn run(command: &str, argv: &[String]) -> Option<(String, i32)> {
    Some(match command {
        "task-timings" => task_timings::run(argv),
        "dev-draft-status" => dev_draft_status::run(argv),
        "config" => config::run(argv),
        "setup" => setup::run(argv),
        other => return dev_tools::run(other, argv).or_else(|| setup_commands::run(other, argv)),
    })
}

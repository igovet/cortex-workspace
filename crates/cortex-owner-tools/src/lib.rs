//! Owner and development tools for the Rust `cortex-acp` entry: the read-only
//! `task-timings` store reader, `config` (the native settings API on stdin and
//! stdout), `setup` (the native automatic first-run pass), the owner setup
//! commands (`status`, `init-storage`, `install-engine`, ...), the no-paid ACP
//! startup smoke, the two paid engine probes (refusing without explicit
//! authorization), the Zed/codeg registration recipes and the owner
//! `uninstall` / `clone-dev-settings` maintenance commands. Stores open only
//! through cortex-core's non-initializing `LiveReadOnly` mode.
pub mod acp_smoke;
pub mod acp_wire;
pub mod client_recipes;
pub mod config;
pub mod dev_tools;
pub mod owner_tools;
pub mod paid_probe;
pub mod py;
pub mod setup;
pub mod setup_commands;
pub mod task_timings;

/// The subcommands, in the order `--help` lists them.
pub const COMMANDS: [&str; 3] = ["task-timings", "config", "setup"];

/// Run one subcommand: `(stdout, exit code)`, or `None` for an unknown name.
pub fn run(command: &str, argv: &[String]) -> Option<(String, i32)> {
    Some(match command {
        "task-timings" => task_timings::run(argv),
        "config" => config::run(argv),
        "setup" => setup::run(argv),
        other => return dev_tools::run(other, argv).or_else(|| setup_commands::run(other, argv)),
    })
}

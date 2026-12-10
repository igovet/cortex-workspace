//! Owner-facing development tools that used to be standalone scripts: the no-paid
//! ACP startup smoke harness, the two paid engine probes (refusing without explicit
//! authorization) and the Zed/codeg registration recipes. Each command prints its
//! own diagnostics.
use crate::{acp_smoke, client_recipes, owner_tools, paid_probe};

pub const COMMANDS: [&str; 7] = [
    "acp-smoke",
    "probe-codex",
    "probe-claude",
    "print-client-recipes",
    "client-recipes",
    "uninstall",
    "clone-dev-settings",
];

/// Run one development tool: `(stdout, exit code)`, or `None` for another command family.
pub fn run(command: &str, argv: &[String]) -> Option<(String, i32)> {
    Some(match command {
        "acp-smoke" => acp_smoke::run(argv),
        "probe-codex" => paid_probe::run("codex", argv),
        "probe-claude" => paid_probe::run("claude", argv),
        "print-client-recipes" | "client-recipes" => client_recipes::run(argv),
        "uninstall" => owner_tools::uninstall(argv),
        "clone-dev-settings" => owner_tools::clone_dev_settings(argv),
        _ => return None,
    })
}

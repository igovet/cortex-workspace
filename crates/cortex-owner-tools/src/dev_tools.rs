//! Owner maintenance commands: `uninstall`, `clone-dev-settings` and `project-stores`. Each command
//! prints its own diagnostics.
use crate::{owner_tools, project_stores};

pub const COMMANDS: [&str; 3] = ["uninstall", "clone-dev-settings", "project-stores"];

/// Run one maintenance tool: `(stdout, exit code)`, or `None` for another command family.
pub fn run(command: &str, argv: &[String]) -> Option<(String, i32)> {
    Some(match command {
        "uninstall" => owner_tools::uninstall(argv),
        "clone-dev-settings" => owner_tools::clone_dev_settings(argv),
        "project-stores" => {
            let args: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            match project_stores::run(&args) {
                Ok(()) => (String::new(), 0),
                Err(error) => {
                    eprintln!("cortex-owner-tools: {}", error.code());
                    eprintln!("Usage: cortex-owner-tools project-stores list | delete STORE_ID --confirm | cleanup-original STORE_ID --confirm | return-to-project PROJECT STORE_ID --confirm | purge-unbound (--all | PROJECT) (--dry-run | --confirm) [--channel release|dev]");
                    (String::new(), 1)
                }
            }
        }
        _ => return None,
    })
}

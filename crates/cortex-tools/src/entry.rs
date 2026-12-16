//! `run_mcp_from_env`: the `mcp` process entry. Only JSON-RPC is ever written to stdout.
use crate::env::McpEnv;
use crate::tools::{is_implemented_tool, CortexTools, ToolConfig};
use cortex_domain::{ChannelRepo, ChannelRole, ProjectRepo};
use cortex_mcp::{Catalogue, Server};
use cortex_store::{FileStore, Home, Resources};
use std::io::{BufRead, Write};
use std::sync::Arc;

/// Exit code when the environment is invalid or the channel does not authenticate.
pub const EXIT_AUTH: i32 = 3;
/// Exit code for any other setup failure (store, resources, catalogue).
pub const EXIT_SETUP: i32 = 4;

pub fn run_mcp_from_env() -> i32 {
    match McpEnv::from_process_env() {
        Ok(env) => run_mcp(env, std::io::stdin().lock(), std::io::stdout().lock()),
        Err(e) => {
            eprintln!("cortex mcp: {e}");
            EXIT_AUTH
        }
    }
}

/// Authenticate, build the catalogue for the channel and serve `input`/`output` until EOF.
pub fn run_mcp<R: BufRead, W: Write>(env: McpEnv, input: R, output: W) -> i32 {
    let home = Home::new(&env.home);
    let store = Arc::new(FileStore::new(home.clone()));
    let channel = match ChannelRepo::authenticate(&*store, &env.task, &env.channel, &env.secret) {
        Ok(Some(c)) => c,
        Ok(None) => {
            eprintln!("cortex mcp: channel authentication failed (unknown, revoked or wrong secret)");
            return EXIT_AUTH;
        }
        Err(e) => {
            eprintln!("cortex mcp: {e}");
            return EXIT_SETUP;
        }
    };
    let setup = |what: &str, e: &dyn std::fmt::Display| {
        eprintln!("cortex mcp: {what}: {e}");
        EXIT_SETUP
    };
    let project = match ProjectRepo::get(&*store, &env.task.project) {
        Ok(Some(p)) => p,
        Ok(None) => return setup("project", &"not found"),
        Err(e) => return setup("project", &e),
    };
    let Some(task_dir) = home.find_task_dir(&env.task) else { return setup("task", &"not found") };
    let resources = Resources::locate_in(&home);
    let catalogue = match resources.tools_json().map_err(|e| e.to_string()).and_then(|t| Catalogue::from_tools_json(&t).map_err(|e| e.to_string())) {
        Ok(c) => c,
        Err(e) => return setup("tools catalogue", &e),
    };
    let (role, profile, stage) = match channel.role() {
        ChannelRole::Coordinator => ("coordinator", None, None),
        ChannelRole::Worker => ("worker", Some(channel.profile()), Some(channel.stage())),
    };
    let tools: Vec<_> = catalogue.tools_for(role, profile, stage).into_iter().filter(|t| is_implemented_tool(&t.name)).collect();
    let cfg = ToolConfig {
        task: env.task.clone(),
        channel: env.channel.clone(),
        secret: env.secret.clone(),
        project_root: project.root().to_path_buf(),
        commands_dir: task_dir.join("commands"),
        resources,
        offered: tools.clone(),
    };
    let handler = match CortexTools::new(store, cfg) {
        Ok(h) => h,
        Err(e) => return setup("project root", &e),
    };
    let server = Server::new(tools, handler);
    match server.serve(input, output) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cortex mcp: io: {e}");
            1
        }
    }
}

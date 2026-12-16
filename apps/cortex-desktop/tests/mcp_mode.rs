//! `cortex-desktop mcp` is the engines' tool channel: stdout is reserved for JSON-RPC.

use std::process::{Command, Stdio};

#[test]
fn mcp_mode_without_channel_env_prints_nothing_on_stdout_and_fails_auth() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cortex-desktop"))
        .arg("mcp")
        .env_remove("CORTEX_CHANNEL_ID")
        .env_remove("CORTEX_CHANNEL_SECRET")
        .env_remove("CORTEX_TASK_ID")
        .env("CORTEX_HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.stdout.is_empty(), "stdout must stay clean, got {:?}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(out.status.code(), Some(cortex_tools::EXIT_AUTH));
    assert!(!out.stderr.is_empty(), "the reason goes to stderr");
}

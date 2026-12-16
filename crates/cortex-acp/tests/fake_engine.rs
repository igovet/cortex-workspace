use cortex_acp::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc::Receiver;

struct Harness {
    client: AcpClient,
    rx: Receiver<AcpEvent>,
    dir: tempfile::TempDir,
}

fn write_script(dir: &Path, script: Value) -> String {
    let p = dir.join("script.json");
    std::fs::write(&p, script.to_string()).unwrap();
    p.to_string_lossy().into_owned()
}

async fn start(engine: EngineKind, script: Value) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), script);
    let log = dir.path().join("log.jsonl");
    let spec = LaunchSpec::new(
        engine,
        vec![env!("CARGO_BIN_EXE_fake-engine").into()],
        dir.path(),
        None,
    )
    .with_env("FAKE_ENGINE_SCRIPT", &script)
    .with_env("FAKE_ENGINE_LOG", log.to_str().unwrap());
    let (client, rx) = AcpClient::launch(spec).await.unwrap();
    client.initialize().await.unwrap();
    Harness { client, rx, dir }
}

fn cfg(h: &Harness) -> SessionConfig {
    let mut c = SessionConfig::new(h.dir.path(), "SYSTEM role=coordinator", h.dir.path().join("instr"));
    c.mcp_servers.push(McpServerEntry {
        name: "cortex".into(),
        command: env!("CARGO_BIN_EXE_echo-mcp").into(),
        args: vec![],
        env: vec![("K".into(), "V".into())],
    });
    c
}

/// Run a prompt while draining events; returns (stop reason, events).
async fn run(h: &mut Harness, sid: &SessionId, text: &str) -> (StopReason, Vec<AcpEvent>) {
    let mut events = vec![];
    let prompt = h.client.prompt(sid, text);
    tokio::pin!(prompt);
    let stop = loop {
        tokio::select! {
            r = &mut prompt => break r.unwrap(),
            Some(e) = h.rx.recv() => events.push(e),
        }
    };
    while let Ok(e) = h.rx.try_recv() {
        events.push(e);
    }
    (stop, events)
}

fn log(h: &Harness) -> Vec<Value> {
    std::fs::read_to_string(h.dir.path().join("log.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn say_streams_text_and_records_session_new() {
    let mut h = start(
        EngineKind::ClaudeAgentAcp,
        json!({"rules":[{"match":"hello","actions":[{"say":"A"},{"say":"B"}]}],"default":[{"say":"fallback"}]}),
    )
    .await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    let (stop, ev) = run(&mut h, &sid, "hello there").await;
    assert_eq!(stop, StopReason::EndTurn);
    let text: String = ev.iter().filter_map(|e| e.agent_text()).collect();
    assert_eq!(text, "AB");
    let (_, ev) = run(&mut h, &sid, "other").await;
    assert_eq!(ev.iter().filter_map(|e| e.agent_text()).collect::<String>(), "fallback");
    let l = log(&h);
    let new = l.iter().find(|r| r["event"] == "session_new").unwrap();
    assert_eq!(new["mcpServers"][0]["name"], "cortex");
    assert_eq!(new["mcpServers"][0]["env"][0], json!({"name":"K","value":"V"}));
    assert_eq!(new["meta"]["systemPrompt"], "SYSTEM role=coordinator");
    h.client.shutdown().await;
}

#[tokio::test]
async fn tool_call_goes_through_mcp_server() {
    let mut h = start(
        EngineKind::ClaudeAgentAcp,
        json!({"default":[{"tool":"echo","args":{"text":"pong"}},{"say":"done"}]}),
    )
    .await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    let (stop, ev) = run(&mut h, &sid, "go").await;
    assert_eq!(stop, StopReason::EndTurn);
    let calls: Vec<ToolCallInfo> = ev.iter().filter_map(|e| e.tool_call()).collect();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].is_update);
    assert_eq!(calls[0].title.as_deref(), Some("mcp__cortex__echo"));
    assert_eq!(calls[1].status.as_deref(), Some("completed"));
    let result = log(&h).into_iter().find(|r| r["event"] == "tool_result").unwrap();
    assert_eq!(result["text"], "pong");
    h.client.shutdown().await;
}

#[tokio::test]
async fn unknown_tool_is_reported_failed() {
    let mut h = start(EngineKind::ClaudeAgentAcp, json!({"default":[{"tool":"nope"}]})).await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    let (_, ev) = run(&mut h, &sid, "go").await;
    let last = ev.iter().rev().find_map(|e| e.tool_call()).unwrap();
    assert_eq!(last.status.as_deref(), Some("failed"));
    h.client.shutdown().await;
}

#[tokio::test]
async fn permission_allows_cortex_and_rejects_others() {
    let mut h = start(
        EngineKind::ClaudeAgentAcp,
        json!({"default":[
            {"request_permission":{"tool":"mcp__cortex__plan_submit"}},
            {"request_permission":{"tool":"Bash"}}]}),
    )
    .await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    let (_, ev) = run(&mut h, &sid, "go").await;
    let perms: Vec<_> = ev
        .iter()
        .filter_map(|e| match e {
            AcpEvent::Permission { tool, allowed, .. } => Some((tool.clone().unwrap(), *allowed)),
            _ => None,
        })
        .collect();
    assert_eq!(perms, vec![("mcp__cortex__plan_submit".to_string(), true), ("Bash".to_string(), false)]);
    let outcomes: Vec<Value> = log(&h)
        .into_iter()
        .filter(|r| r["event"] == "permission_outcome")
        .map(|r| r["outcome"].clone())
        .collect();
    assert_eq!(outcomes[0], json!({"outcome":"selected","optionId":"allow"}));
    assert_eq!(outcomes[1], json!({"outcome":"selected","optionId":"deny"}));
    h.client.shutdown().await;
}

#[tokio::test]
async fn model_and_effort_applied_via_config_options() {
    let h = start(EngineKind::ClaudeAgentAcp, json!({})).await;
    let mut c = cfg(&h);
    c.model = Some("fake-model-2".into());
    c.effort = Some("high".into());
    let sid = h.client.new_session(&c).await.unwrap();
    let opts = h.client.config_options(&sid);
    let cur = |id: &str| opts.as_array().unwrap().iter().find(|o| o["id"] == id).unwrap()["currentValue"].clone();
    assert_eq!(cur("model"), "fake-model-2");
    assert_eq!(cur("effort"), "high");
    assert!(matches!(
        h.client.set_config_option(&sid, "model", "bogus").await,
        Err(AcpError::NotOffered { .. })
    ));
    h.client.shutdown().await;
}

#[tokio::test]
async fn advertised_models_come_from_fake_engine_models_env() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), json!({}));
    let spec = LaunchSpec::new(EngineKind::ClaudeAgentAcp, vec![env!("CARGO_BIN_EXE_fake-engine").into()], dir.path(), None)
        .with_env("FAKE_ENGINE_SCRIPT", &script)
        .with_env("FAKE_ENGINE_MODELS", "opus, sonnet,haiku");
    let (client, _rx) = AcpClient::launch(spec).await.unwrap();
    client.initialize().await.unwrap();
    let mut c = SessionConfig::new(dir.path(), "SYS", dir.path().join("instr"));
    c.model = Some("sonnet".into());
    let sid = client.new_session(&c).await.unwrap();
    let opts = client.config_options(&sid);
    let model = opts.as_array().unwrap().iter().find(|o| o["id"] == "model").unwrap().clone();
    assert_eq!(model["currentValue"], "sonnet");
    let values: Vec<&str> = model["options"].as_array().unwrap().iter().map(|o| o["value"].as_str().unwrap()).collect();
    assert_eq!(values, ["opus", "sonnet", "haiku"], "trimmed, in order");
    assert!(matches!(client.set_config_option(&sid, "model", "fake-model").await, Err(AcpError::NotOffered { .. })));
    client.shutdown().await;
}

/// Real claude-agent-acp advertises `opus[1m]` (not `opus`) and `default`; routing names the family `opus`.
#[tokio::test]
async fn model_family_name_resolves_to_the_advertised_variant() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), json!({}));
    let spec = LaunchSpec::new(EngineKind::ClaudeAgentAcp, vec![env!("CARGO_BIN_EXE_fake-engine").into()], dir.path(), None)
        .with_env("FAKE_ENGINE_SCRIPT", &script)
        .with_env("FAKE_ENGINE_MODELS", "default,opus[1m],sonnet,haiku");
    let (client, _rx) = AcpClient::launch(spec).await.unwrap();
    client.initialize().await.unwrap();
    let mut c = SessionConfig::new(dir.path(), "SYS", dir.path().join("instr"));
    c.model = Some("opus".into());
    let sid = client.new_session(&c).await.unwrap();
    let opts = client.config_options(&sid);
    let model = opts.as_array().unwrap().iter().find(|o| o["id"] == "model").unwrap().clone();
    assert_eq!(model["currentValue"], "opus[1m]");
    assert!(matches!(client.set_config_option(&sid, "model", "opu").await, Err(AcpError::NotOffered { .. })), "no fuzzy prefix matching");
    client.shutdown().await;
}

#[tokio::test]
async fn cancel_interrupts_a_running_turn() {
    let mut h = start(EngineKind::ClaudeAgentAcp, json!({"default":[{"sleep_ms":10000}]})).await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    let client = &h.client;
    let (stop, _) = tokio::join!(
        async { client.prompt(&sid, "x").await.unwrap() },
        async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            client.cancel(&sid).await.unwrap();
        }
    );
    assert_eq!(stop, StopReason::Cancelled);
    while h.rx.try_recv().is_ok() {}
    h.client.shutdown().await;
}

#[tokio::test]
async fn engine_error_and_stop_reason_surface() {
    let mut h = start(
        EngineKind::ClaudeAgentAcp,
        json!({"rules":[{"match":"fail","actions":[{"fail":"boom"}]},{"match":"refuse","actions":[{"stop_reason":"refusal"}]}]}),
    )
    .await;
    let sid = h.client.new_session(&cfg(&h)).await.unwrap();
    match h.client.prompt(&sid, "fail").await {
        Err(AcpError::Rpc { code, message, .. }) => assert_eq!((code, message.as_str()), (-32000, "boom")),
        o => panic!("{o:?}"),
    }
    let (stop, _) = run(&mut h, &sid, "refuse").await;
    assert_eq!(stop, StopReason::Refusal);
    h.client.shutdown().await;
}

#[tokio::test]
async fn shutdown_kills_engine_and_fails_calls() {
    let h = start(EngineKind::ClaudeAgentAcp, json!({})).await;
    let pid = h.client.pid().unwrap() as i32;
    h.client.shutdown().await;
    assert_eq!(unsafe { libc_kill(pid) }, -1, "process should be gone");
    assert!(matches!(h.client.initialize().await, Err(AcpError::Closed)));
}

unsafe fn libc_kill(pid: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid, 0) }
}

#[tokio::test]
async fn eof_surfaces_closed_event() {
    let dir = tempfile::tempdir().unwrap();
    let spec = LaunchSpec::new(EngineKind::ClaudeAgentAcp, vec!["/bin/true".into()], dir.path(), None);
    let (client, mut rx) = AcpClient::launch(spec).await.unwrap();
    assert!(matches!(rx.recv().await, Some(AcpEvent::Closed { .. })));
    assert!(client.initialize().await.is_err());
}

#[tokio::test]
async fn spawn_failure_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let spec = LaunchSpec::new(EngineKind::CodexAcp, vec!["/nonexistent/engine".into()], dir.path(), None);
    assert!(matches!(AcpClient::launch(spec).await, Err(AcpError::Spawn(_))));
}

#[tokio::test]
async fn unknown_client_request_gets_method_not_found() {
    // A tiny shell "engine" that sends fs/read_text_file and echoes the reply as an update.
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
read init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
echo '{"jsonrpc":"2.0","id":"q1","method":"fs/read_text_file","params":{"sessionId":"s","path":"/x"}}'
read reply
printf '{"jsonrpc":"2.0","method":"x/reply","params":{"raw":%s}}\n' "$reply"
sleep 1
"#;
    let spec = LaunchSpec::new(
        EngineKind::ClaudeAgentAcp,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        dir.path(),
        None,
    );
    let (client, mut rx) = AcpClient::launch(spec).await.unwrap();
    client.initialize().await.unwrap();
    loop {
        match rx.recv().await.unwrap() {
            AcpEvent::Notice { method, params } if method == "x/reply" => {
                assert_eq!(params["raw"]["id"], "q1");
                assert_eq!(params["raw"]["error"]["code"], -32601);
                break;
            }
            _ => {}
        }
    }
    client.shutdown().await;
}

/// Live smoke test: initialize and open a session with the real claude-agent-acp.
/// Costs nothing (no prompt). Run with `cargo test -p cortex-acp -- --ignored`.
#[tokio::test]
#[ignore]
async fn live_claude_agent_acp_initializes_and_opens_session() {
    let dir = tempfile::tempdir().unwrap();
    let spec = LaunchSpec::new(
        EngineKind::ClaudeAgentAcp,
        vec!["claude-agent-acp".into()],
        dir.path(),
        None,
    );
    let (client, _rx) = AcpClient::launch(spec).await.unwrap();
    client.initialize().await.unwrap();
    let c = SessionConfig::new(dir.path(), "You are a test.", dir.path().join("i"));
    let sid = client.new_session(&c).await.unwrap();
    assert!(!sid.as_str().is_empty());
    client.shutdown().await;
}

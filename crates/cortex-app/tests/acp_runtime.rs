//! Integration: the real `AcpRuntime` against cortex-acp's `fake-engine` binary.
//! Skips when the binary cannot be located or built.
use cortex_app::*;
use cortex_domain::testing::InMemoryStore;
use cortex_domain::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

fn fake_engine() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let debug_dir = exe.parent()?.parent()?; // target/<profile>/deps/<test> -> target/<profile>
    let bin = debug_dir.join("fake-engine");
    if !bin.exists() {
        let _ = std::process::Command::new(env!("CARGO")).args(["build", "-p", "cortex-acp", "--bins"]).status();
    }
    bin.exists().then_some(bin)
}

#[tokio::test]
async fn session_opens_prompts_and_records_transcript_through_the_runtime() {
    let Some(bin) = fake_engine() else {
        eprintln!("skipping: fake-engine not available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, json!({"default":[{"say":"hello from the fake engine"}]}).to_string()).unwrap();

    let store = Arc::new(InMemoryStore::new());
    let conns: Connections = serde_json::from_value(json!({"connections":{"cn_1":{
        "id":"cn_1","engine":"claude-agent-acp","launch_command":[bin],
        "credential_ref":{"kind":"engine_native_dir","path": dir.path().join("cred")}}}})).unwrap();
    SettingsRepo::save_connections(&*store, &conns).unwrap();

    let mut cfg = AcpRuntimeConfig::new(dir.path().join("sessions"));
    cfg.extra_env = vec![("FAKE_ENGINE_SCRIPT".into(), script.to_string_lossy().into_owned())];
    cfg.mcp_command = PathBuf::from("/bin/true");
    let runtime = AcpRuntime::new(store.clone(), cfg);

    let route = Route::new("claude-agent-acp", "fake-model", Effort::Medium).unwrap();
    let session = runtime
        .open_session(SessionRequest {
            session_id: "t_1-coordinator".into(),
            route,
            role: SessionRole::Coordinator,
            profile: "orchestrator".into(),
            stage: "planning".into(),
            system_prompt: "SYSTEM role=coordinator".into(),
            mcp_env: vec![("CORTEX_HOME".into(), "/h".into())],
            cwd: dir.path().to_path_buf(),
        })
        .await
        .expect("session opens");

    let mut events = vec![];
    let mut sink = |v: serde_json::Value| events.push(v);
    let stop = session.prompt("do the thing", &mut sink).await.unwrap();
    assert_eq!(stop, StopReason::EndTurn);
    assert!(events.iter().any(|e| e["sessionUpdate"] == "agent_message_chunk" && e["content"]["text"] == "hello from the fake engine"), "{events:?}");
    session.close().await;

    // Through the orchestrator's recording wrapper the same events land in the transcript; here we check the
    // store-side contract the UI relies on by writing what the runtime emitted.
    let at = TaskRef::new(ProjectId::parse("p_1").unwrap(), TaskId::parse("t_1").unwrap());
    for e in &events {
        TranscriptLog::append(&*store, &at, "coordinator", &json!({"at":"2026-01-01T00:00:00Z","kind":"update","update":e})).unwrap();
    }
    let msgs = cortex_app::services::coordinator_messages(&TranscriptLog::read(&*store, &at, "coordinator").unwrap());
    assert_eq!(msgs[0].text, "hello from the fake engine");
}

#[tokio::test]
async fn unresolvable_engine_reports_a_clear_error() {
    let store = Arc::new(InMemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AcpRuntimeConfig::new(dir.path());
    cfg.manifest_path = dir.path().join("none.json");
    cfg.path_var = Some("/nonexistent".into());
    let runtime = AcpRuntime::new(store, cfg);
    let err = runtime
        .open_session(SessionRequest {
            session_id: "s".into(),
            route: Route::new("opencode", "m", Effort::Low).unwrap(),
            role: SessionRole::Worker,
            profile: "worker-general".into(),
            stage: "execution".into(),
            system_prompt: String::new(),
            mcp_env: vec![],
            cwd: dir.path().to_path_buf(),
        })
        .await
        .err()
        .expect("must fail");
    assert!(err.to_string().contains("opencode"), "{err}");
    assert!(err.is_route_unavailable(), "an engine that cannot be launched makes the route unavailable: {err:?}");
}

fn request(route: Route, cwd: &std::path::Path) -> SessionRequest {
    SessionRequest {
        session_id: "s".into(),
        route,
        role: SessionRole::Worker,
        profile: "worker-general".into(),
        stage: "execution".into(),
        system_prompt: String::new(),
        mcp_env: vec![],
        cwd: cwd.to_path_buf(),
    }
}

fn runtime_with_fake_engine(bin: &std::path::Path, dir: &std::path::Path, models: &str, engine: &str) -> AcpRuntime {
    let store = Arc::new(InMemoryStore::new());
    let conns: Connections = serde_json::from_value(json!({"connections":{"cn_1":{
        "id":"cn_1","engine":engine,"launch_command":[bin],
        "credential_ref":{"kind":"engine_native_dir","path": dir.join("cred")}}}})).unwrap();
    SettingsRepo::save_connections(&*store, &conns).unwrap();
    let script = dir.join("script.json");
    std::fs::write(&script, json!({"default":[{"say":"hi"}]}).to_string()).unwrap();
    let mut cfg = AcpRuntimeConfig::new(dir.join("sessions"));
    cfg.extra_env = vec![
        ("FAKE_ENGINE_SCRIPT".into(), script.to_string_lossy().into_owned()),
        ("FAKE_ENGINE_MODELS".into(), models.into()),
    ];
    cfg.mcp_command = PathBuf::from("/bin/true");
    AcpRuntime::new(store, cfg)
}

#[tokio::test]
async fn a_model_the_engine_does_not_offer_is_a_route_unavailable_error() {
    let Some(bin) = fake_engine() else {
        eprintln!("skipping: fake-engine not available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime_with_fake_engine(&bin, dir.path(), "default,opus[1m],sonnet,haiku", "claude-agent-acp");
    let route = Route::new("claude-agent-acp", "claude-sonnet-5", Effort::Medium).unwrap();
    let err = rt.open_session(request(route.clone(), dir.path())).await.err().expect("model is not offered");
    match err {
        RuntimeError::RouteUnavailable { route: r, reason } => {
            assert_eq!(r, route);
            assert!(reason.contains("claude-sonnet-5") && reason.contains("not offered"), "{reason}");
        }
        other => panic!("expected RouteUnavailable, got {other:?}"),
    }
    // an offered model (matched by the `sonnet` prefix rule or exactly) still opens
    let ok = Route::new("claude-agent-acp", "haiku", Effort::Medium).unwrap();
    rt.open_session(request(ok, dir.path())).await.expect("offered model opens").close().await;
}

#[tokio::test]
async fn an_effort_the_engine_does_not_offer_is_a_route_unavailable_error() {
    let Some(bin) = fake_engine() else {
        eprintln!("skipping: fake-engine not available");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime_with_fake_engine(&bin, dir.path(), "haiku", "claude-agent-acp");
    // the fake engine offers low/medium/high only
    let route = Route::new("claude-agent-acp", "haiku", Effort::Max).unwrap();
    let err = rt.open_session(request(route, dir.path())).await.err().expect("effort is not offered");
    assert!(err.is_route_unavailable(), "{err:?}");
    assert!(err.to_string().contains("not offered"), "{err}");
}

#[tokio::test]
async fn an_engine_that_fails_to_initialize_is_a_route_unavailable_error() {
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken-engine");
    std::fs::write(&broken, "#!/bin/sh\necho 'auth required' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&broken, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let rt = runtime_with_fake_engine(&broken, dir.path(), "haiku", "claude-agent-acp");
    let route = Route::new("claude-agent-acp", "haiku", Effort::Low).unwrap();
    let err = rt.open_session(request(route, dir.path())).await.err().expect("engine is broken");
    assert!(err.is_route_unavailable(), "{err:?}");
    assert!(err.to_string().contains("auth required"), "stderr tail is part of the reason: {err}");
}

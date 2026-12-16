//! Live orchestration run against REAL engines (costs tokens). Not part of `cargo test`.
//!
//!   cargo build -p cortex-tools --bins && cargo run -p cortex-app --example live_task
//!
//! Env: `LIVE_COORD=sonnet` forces the coordinator model (default: the owner's `defaults.json`),
//! `LIVE_GOAL` overrides the goal, `LIVE_TIMEOUT_MIN` (default 15), `LIVE_KEEP=1` keeps the temp dirs.
//! The owner's `~/.config/cortex-workspace/config` is only READ (routing/defaults/profiles are copied).
use cortex_app::*;
use cortex_store::Home;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let owner_cfg = PathBuf::from(std::env::var("HOME").unwrap()).join(".config/cortex-workspace/config");
    let home_dir = tempfile::tempdir().unwrap();
    let project_dir = tempfile::tempdir().unwrap();
    let config = home_dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    for f in ["routing.json", "defaults.json", "routing-profiles.json"] {
        std::fs::copy(owner_cfg.join(f), config.join(f)).unwrap();
    }
    if let Ok(model) = std::env::var("LIVE_COORD") {
        let p = config.join("defaults.json");
        let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["defaults"]["coordinator"]["model"] = json!(model);
        std::fs::write(&p, v.to_string()).unwrap();
        println!("[live] coordinator forced to {model}");
    }
    let conn = |engine: &str, bin: &str, cred: &str, id: &str| {
        json!({"id":id,"name":engine,"engine":engine,"provider":"x","launch_command":[bin],
        "credential_ref":{"kind":"engine_native_dir","owned":false,"path":cred},"auth_mode":"native_account",
        "state":"configured","max_concurrent_sessions":30,"endpoint":null,"key_kind":null,"qualified":true,
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"})
    };
    let conns = json!({"schema_version":1,"override_history":{},"connections":{
        "cn_claude": conn("claude-agent-acp", "/home/igovet/.local/bin/claude-agent-acp", "/home/igovet/.claude", "cn_claude"),
        "cn_codex": conn("codex-acp", "/home/igovet/.local/bin/codex-acp", "/home/igovet/.codex", "cn_codex")}});
    std::fs::write(config.join("connections.json"), serde_json::to_string_pretty(&conns).unwrap()).unwrap();

    // project: git repo with a tiny README
    let pd = project_dir.path();
    std::fs::write(pd.join("README.md"), "# Tiny project\n").unwrap();
    for args in [&["init", "-q"][..], &["add", "."], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]] {
        std::process::Command::new("git").args(args).current_dir(pd).status().unwrap();
    }

    let exe = std::env::current_exe().unwrap();
    let target = exe.parent().unwrap().parent().unwrap(); // target/<profile>
    let mcp = target.join("cortex-tools-mcp");
    assert!(mcp.is_file(), "build it first: cargo build -p cortex-tools --bins ({mcp:?})");

    let app = App::open_with(Home::new(home_dir.path()), |rt, orch| {
        rt.mcp_command = mcp.clone();
        rt.mcp_args = vec![];
        rt.request_timeout = Duration::from_secs(180);
        orch.poll = Duration::from_millis(500);
    })
    .expect("open app");
    app.set_notify_interval(Duration::ZERO);
    let project = app.create_project("live", pd).unwrap();
    let goal = std::env::var("LIVE_GOAL").unwrap_or_else(|_| "Создай файл hello.txt с текстом 'Привет из Cortex' и проверь, что он существует.".into());
    println!("[live] home={} project={}", home_dir.path().display(), pd.display());
    let at = app.create_task(project.id(), &goal).unwrap();
    let start = Instant::now();
    let limit = Duration::from_secs(60 * std::env::var("LIVE_TIMEOUT_MIN").ok().and_then(|s| s.parse().ok()).unwrap_or(15));
    let mut last = String::new();
    let view = loop {
        let v = app.task_view(&at).unwrap();
        let mut snap = format!("state={}", v.state);
        for w in &v.workers {
            snap += &format!(" | {}[{} {} a{}]", w.node_id, w.status, w.route.clone().unwrap_or_default(), w.attempts);
        }
        if snap != last {
            println!("[{:>4}s] {snap}", start.elapsed().as_secs());
            last = snap;
        }
        if matches!(v.state.as_str(), "completed" | "failed" | "cancelled" | "waiting_user") || start.elapsed() > limit {
            break v;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    println!("\n===== FINAL: {} in {}s failure={:?}", view.state, start.elapsed().as_secs(), view.failure);
    for w in &view.workers {
        println!("-- {} kind={} role={} status={} route={:?} err={:?}\n   summary={:?} verdict={:?}", w.node_id, w.kind, w.role, w.status, w.route, w.error, w.summary, w.verdict);
    }
    println!("-- answer: {:?}", view.answer);
    println!("-- synthesis: {:#?}", view.synthesis);
    println!("-- verification: {:#?}", view.verification);
    for m in &view.messages {
        println!("-- msg[{}]: {}", m.role, m.text.chars().take(600).collect::<String>());
    }
    println!("-- project files:");
    let _ = std::process::Command::new("sh").arg("-c").arg(format!("cd {} && find . -path ./.git -prune -o -type f -print -exec head -c 300 {{}} \\;", pd.display())).status();
    let task_dir = Home::new(home_dir.path()).find_task_dir(&at);
    println!("-- task dir: {task_dir:?}");
    if let Some(d) = task_dir {
        for e in std::fs::read_dir(d.join("sessions")).into_iter().flatten().flatten() {
            println!("   transcript {}", e.path().display());
        }
    }
    if std::env::var("LIVE_KEEP").is_ok() {
        let (h, p) = (home_dir.keep(), project_dir.keep());
        println!("-- kept: {} {}", h.display(), p.display());
    }
}

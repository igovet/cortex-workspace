//! The per-command supervisor's preparation report, through the real binary entry.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

/// A preparation the sandbox refuses (a private-named link back to the project root)
/// tells the service why, with numeric stage timings and nothing else, and never
/// asks to launch.
#[test]
fn a_refused_preparation_reports_its_cause_and_stage_timings() {
    let base = std::env::temp_dir().join(format!(
        "command-supervisor-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let project = base.join("project");
    std::fs::create_dir_all(project.join("nested")).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A control path that cannot be resolved refuses preparation.
    let missing = base.join("missing-codex-home");
    let spec = json!({"root":project,"cwd":project,"argv":["/bin/sh","-c","echo ran > ran"],
        "profile":"guarded","writes":[project],"protected":[],"output":base.join("out"),
        "status":base.join("status"),"stop":base.join("stop"),"reference":"native-command:fixture",
        "timeout":5});
    let mut child = Command::new(
        std::env::var_os("CARGO_BIN_EXE_workspace-service").expect("Cargo test binary: workspace-service"),
    )
        .arg("--native-command-supervisor")
        .env("CODEX_HOME", &missing)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{spec}").unwrap();
    // Closing the pipe means a wrongly accepted preparation fails fast instead of waiting for "go".
    drop(input);
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let status = child.wait().unwrap();
    let report: Value = serde_json::from_str(&line).unwrap();
    assert!(!status.success());
    assert_eq!(
        report["failed"], "sandbox_unavailable:invalid_control_path",
        "{report}"
    );
    let timings = report["timings"].as_object().unwrap();
    assert!(timings.contains_key("preparation_ms"), "{report}");
    assert!(timings.values().all(Value::is_u64), "{report}");
    assert!(!project.join("ran").exists());
    assert!(!base.join("status").exists());
    std::fs::remove_dir_all(&base).unwrap();
}

struct LaunchFixture(std::path::PathBuf);

impl LaunchFixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "deadline-supervisor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}

impl Drop for LaunchFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct SupervisorChild(std::process::Child, std::path::PathBuf);

impl Drop for SupervisorChild {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        let _ = std::fs::write(&self.1, "stop");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < until {
            if self.0.try_wait().is_ok_and(|status| status.is_some()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch_at_deadline(outside: bool, already_running: bool) {
    use cortex_engine::broker::{launch_deadline_expired, CommandRequest};
    use std::{fs, os::unix::fs::OpenOptionsExt, time::Duration};

    let fixture = LaunchFixture::new();
    let base = &fixture.0;
    let project = base.join("project");
    fs::create_dir(&project).unwrap();
    let path = |name| base.join(name);
    for name in ["codex", "config", "data", "state", "cache"] {
        fs::create_dir(path(name)).unwrap();
    }
    for name in ["out", "late"] {
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path(name))
            .unwrap();
    }
    let (_keep_open, open) = tokio::sync::watch::channel(false);
    let absolute = CommandRequest::new(open, Duration::from_secs(2)).deadline();
    let profile = if outside {
        "outside_confirmed"
    } else {
        "development"
    };
    let mut spec = json!({"root":project,"cwd":project,
        "argv":["/bin/sh","-ec","printf x >> ran; while [ ! -f finish ]; do sleep 0.02; done"],
        "profile":profile,"auto":true,"writes":[project],"protected":[],"output":path("out"),
        "status":path("status"),"stop":path("stop"),"reference":"native-command:deadline-fixture",
        "timeout":8,"launch_deadline_ns":absolute});
    if outside {
        spec["outside"] = json!({"late":path("late"),"wait_supported":true});
    }
    if !already_running {
        fs::write(project.join("finish"), "").unwrap();
    }
    let child = Command::new(
        std::env::var_os("CARGO_BIN_EXE_workspace-service").expect("Cargo test binary: workspace-service"),
    )
        .arg("--native-command-supervisor")
        .env("HOME", base)
        .env("CODEX_HOME", path("codex"))
        .env("XDG_CONFIG_HOME", path("config"))
        .env("XDG_DATA_HOME", path("data"))
        .env("XDG_STATE_HOME", path("state"))
        .env("XDG_CACHE_HOME", path("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = SupervisorChild(child, path("stop"));
    let mut input = child.0.stdin.take().unwrap();
    writeln!(input, "{spec}").unwrap();
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "supervisor never became ready"
        );
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["ready"].is_object() {
            break;
        }
        assert_eq!(message["authorize"], true, "{message}");
        writeln!(input, "go").unwrap();
    }
    let wait = |condition: &dyn Fn() -> bool| {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                std::time::Instant::now() < until,
                "fixture did not reach expected launch state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let ran = project.join("ran");
    assert!(!ran.exists());
    if !already_running {
        wait(&|| launch_deadline_expired(Some(absolute)));
    }
    // Send go even in the expired branch to test the child-side fence rather
    // than obtaining a preflight refusal on the parent side of the handshake.
    writeln!(input, "go").unwrap();
    drop(input);
    if already_running {
        wait(&|| ran.exists());
        assert!(
            !launch_deadline_expired(Some(absolute)),
            "payload did not start before the deadline"
        );
        wait(&|| launch_deadline_expired(Some(absolute)));
        fs::write(project.join("finish"), "").unwrap();
    }
    assert!(child.0.wait().unwrap().success());
    let status: Value = serde_json::from_slice(&fs::read(path("status")).unwrap()).unwrap();
    assert_eq!(status["state"], "finished");
    if already_running {
        assert_eq!(status["exit_code"], 0, "{status}");
        assert_eq!(fs::read_to_string(ran).unwrap(), "x");
    } else {
        assert_eq!(status["launched"], false, "{status}");
        assert_eq!(status["failure"], "command_not_started");
        assert_eq!(status["cause"], "command_request_expired_before_start");
        assert!(!ran.exists());
    }
}

#[test]
fn the_final_payload_boundary_enforces_the_original_launch_deadline() {
    launch_at_deadline(false, false);
    launch_at_deadline(true, false);
}

#[test]
fn an_already_started_payload_keeps_its_execution_deadline() {
    launch_at_deadline(true, true);
}

//! The standalone stdio agent never renews credit evidence.
//!
//! It shares the per-connection usage cache with the Workspace service, but only reads
//! it: renewal belongs to the Workspace background pass. Credit evidence older than its
//! lifetime is unknown and never covers an exhausted plan, so an agent that finds only
//! aged evidence fails closed. These tests run the real route selection of
//! `ConfiguredRoutes` over a disposable HOME/XDG with a stand-in `codex` that records
//! every run: no engine, no account, no paid call.
use serde_json::{json, Value};
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::Duration,
};
use workspace_service::{
    config_read_model::usage_refresh as usage,
    native_routes::{ConfiguredRoutes, RouteEnvironment},
    native_runtime::NativeRoutes,
};

const CONN: &str = "cn_0123456789ab";
/// The process environment and the global renewal table are shared by these tests.
static SERIAL: Mutex<()> = Mutex::new(());

const RATE_LIMITS: &str = r#"{"limitId":"codex","primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":4102444800},"credits":{"hasCredits":true,"unlimited":true,"balance":null}}"#;

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
fn sha256_hex(bytes: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sha256sum");
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap()[..64].to_owned()
}

/// A disposable agent host: the roots the stdio agent resolves, one configured Codex
/// connection and a stand-in `codex` that records each run.
struct Host {
    base: PathBuf,
    environment: RouteEnvironment,
    reads: PathBuf,
}
impl Host {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("acp-cache-only-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Exactly what `main` does with the raw host roots of this compiled channel.
        let environment = cortex_acp::startup::channel_environment(RouteEnvironment {
            home: base.join("home"),
            config: base.join("config"),
            state: base.join("state"),
            routing_override: None,
        });
        let h = Self {
            reads: base.join("reads"),
            base,
            environment,
        };
        for dir in [
            h.environment.home.join(".codex"),
            h.environment.config.join("cortex"),
            h.environment.state.join(format!("cortex/catalog/{CONN}")),
            h.environment.state.join("cortex/quota"),
            h.base.join("bin"),
            h.base.join("project/.cortex"),
            h.base.join("project/.cortex-dev"),
        ] {
            h.private(&dir);
        }
        h.routes();
        h.stand_in();
        h
    }
    /// Create `dir` and every missing ancestor below the base, owner-only.
    fn private(&self, dir: &Path) {
        let mut parts = vec![];
        let mut current = dir;
        while current != self.base {
            parts.push(current.to_owned());
            current = current.parent().expect("below the base");
        }
        for part in parts.into_iter().rev() {
            let _ = std::fs::create_dir(&part);
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    fn write(&self, path: PathBuf, bytes: &[u8], mode: u32) {
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    fn routes(&self) {
        let launch = vec!["/bin/true".to_owned()];
        let mut record = json!({"id":CONN,"name":"Fixture","key_kind":null,
            "created_at":"2026-11-12T00:00:00Z","updated_at":"2026-11-12T00:00:00Z",
            "engine":"codex-acp","provider":"fixture",
            "endpoint":null,"launch_command":launch,"auth_mode":"native_account",
            "qualified":true,"state":"configured",
            "credential_ref":{"kind":"engine_native_dir",
                "path":self.environment.home.join(".codex"),"owned":false},
            "max_concurrent_sessions":4});
        record["approved_fingerprint"] =
            json!(workspace_service::config_read_model::route_fingerprint(
                "codex-acp",
                "fixture",
                None,
                Some(launch.as_slice())
            ));
        let folder = self.environment.config.join("cortex");
        self.write(
            folder.join("connections.json"),
            &serde_json::to_vec(&json!({"schema_version":1,"connections":{CONN:record}})).unwrap(),
            0o600,
        );
        self.write(
            folder.join("routing.json"),
            &serde_json::to_vec(
                &json!({"model_policy_version":2,"enabled":{"codex-acp":["sol"]},
                "models":{"codex-acp":{"auto":["sol"],"tiers":{"sol":["standard","deep"]},
                    "policy":{"sol":{"request_names":["sol"],"preferred_for":["review"]}}}},
                "pin":{}}),
            )
            .unwrap(),
            0o600,
        );
        let mut pairs: Vec<(String, String)> = ["low", "medium", "high", "xhigh"]
            .iter()
            .map(|e| ("thought_level".to_owned(), (*e).to_owned()))
            .collect();
        pairs.sort();
        let body = json!({"engine":"codex-acp","connection_id":CONN,"model":"sol",
            "supported_parameters":pairs});
        let id = format!(
            "xr_{}",
            &sha256_hex(&serde_json::to_vec(&body).unwrap())[..24]
        );
        self.write(
            self.environment
                .state
                .join(format!("cortex/catalog/{CONN}/cs_fixture.json")),
            &serde_json::to_vec(
                &json!({"snapshot_id":"cs_fixture","unavailable_reason":null,
                "entries":[{"route":{"id":id,"engine":"codex-acp","connection_id":CONN,
                    "model":"sol","supported_parameters":pairs},
                "connection_id":CONN,"catalog_snapshot_id":"cs_fixture",
                "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                    "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}}]}),
            )
            .unwrap(),
            0o600,
        );
    }
    /// A `codex` that records each run and answers `account/rateLimits/read` with
    /// unlimited credits at 100%, as the app server does. The agent must never run it.
    fn stand_in(&self) {
        let codex = self.base.join("bin/codex");
        let script = format!(
            "#!/bin/sh\necho run >> '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"id\":2'*) printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"rateLimits\":{RATE_LIMITS}}}}}'; exit 0;;\n  esac\ndone\n",
            self.reads.display()
        );
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&codex)
                .unwrap();
            file.write_all(script.as_bytes()).unwrap();
            file.sync_all().unwrap();
        }
        // A concurrent fork can still hold the writer for a moment (ETXTBSY): run it once.
        for _ in 0..200 {
            match Command::new(&codex).stdin(Stdio::null()).output() {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("stand-in codex: {e}"),
            }
        }
        std::fs::write(&self.reads, b"").unwrap();
    }
    /// The connection's probe record: written by the seeding (as by the Workspace
    /// service), and by any authenticated read.
    fn probe(&self) -> Option<String> {
        std::fs::read_to_string(
            self.environment
                .state
                .join(format!("cortex/quota/{CONN}.cli-probe.json")),
        )
        .ok()
    }
    fn reads(&self) -> usize {
        std::fs::read_to_string(&self.reads)
            .unwrap()
            .lines()
            .count()
    }
    /// The authenticated read of the default scope, `age` seconds old, as the Workspace
    /// service wrote it into the shared cache: covered, 100%.
    fn seed(&self, age: f64) {
        let at = now() - age;
        let response = json!({"id":2,"result":{"rateLimits":serde_json::from_str::<Value>(RATE_LIMITS).unwrap()}});
        let outcome = usage::refresh(&self.environment.state, CONN, at, || {
            usage::parse_codex(&response, at)
        })
        .unwrap();
        assert_eq!(outcome, usage::Refresh::Checked { ok: true });
    }
    /// The connection the automatic worker and review route picks (`None`: no route).
    fn worker(&self) -> Option<String> {
        ConfiguredRoutes {
            environment: self.environment.clone(),
            relay: PathBuf::from("/bin/true"),
        }
        .worker_route(
            &self.base.join("project"),
            "worker-code-reviewer",
            &json!({}),
            &cortex_core::routing::Evidence::default(),
            false,
            None,
        )
        .ok()
        .map(|selected| selected.connection.to_string())
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// The stdio agent only reads the shared cache. Covered credit evidence the Workspace
/// wrote and that is still fresh covers the exhausted plan; the same evidence once its
/// lifetime (900 s) has elapsed is unknown, so the route is not covered. In neither case
/// does the agent start a provider read, bind a renewal or rewrite the probe record.
#[test]
fn the_stdio_agent_reads_cached_credit_evidence_and_never_probes_a_provider() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var(workspace_service::native_routes::credit_renewal::OFF);

    let fresh = Host::new("fresh");
    fresh.seed(10.0);
    let fresh_probe = fresh.probe();
    assert!(fresh_probe.is_some());
    assert_eq!(
        fresh.worker().as_deref(),
        Some(CONN),
        "fresh cached credits cover the exhausted plan"
    );

    let aged = Host::new("aged");
    aged.seed(1000.0);
    let aged_probe = aged.probe();
    assert!(aged_probe.is_some());
    assert_eq!(
        aged.worker(),
        None,
        "expired cached credit evidence is not covered: the agent fails closed"
    );
    // Nothing in the agent starts a pass or a read: repeated decisions stay cache-only.
    for _ in 0..5 {
        assert_eq!(aged.worker(), None);
    }
    std::thread::sleep(Duration::from_millis(300));
    for (host, seeded) in [(&fresh, fresh_probe), (&aged, aged_probe)] {
        assert_eq!(host.reads(), 0, "no provider process was started");
        assert_eq!(
            host.probe(),
            seeded,
            "the probe record is exactly what the seeding wrote"
        );
        assert!(
            !workspace_service::native_routes::credit_renewal::request(&host.environment.state),
            "no renewal is bound to the agent's state root"
        );
    }
}

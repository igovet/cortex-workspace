//! The Settings read and save never wait for the renewal of usage evidence, never
//! read a provider themselves, not even for a provider that holds the very connection
//! that would decide a route, and a save never holds the owner-configuration lock
//! across a read. The one model is placed in the Light tier too, so the automatic
//! auxiliary route (a Light candidate) really ranks it on the cached evidence.
//!
//! The real `auxiliary_models::project` (the Settings read) and `save_with` (the Settings
//! save under `owner_lock`, validating a changed choice with the real
//! `RouteResolver::load_machine`) run against a registered Codex connection whose
//! covering credits expired by age, with an injected provider that is held in flight.
use super::*;
use crate::{
    config_read_model::usage_refresh as usage,
    native_routes::{catalog_route_id, credit_renewal, RouteEnvironment, RouteResolver},
};
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

const CONN: &str = "cn_0123456789ab";

struct Fixture {
    root: PathBuf,
    config: crate::Config,
    environment: RouteEnvironment,
}
impl Fixture {
    fn new() -> Self {
        // The save derives its configuration folder from the channel's Dev roots.
        assert!(
            workspace_protocol::channel::current().is_dev(),
            "these tests run on the Dev channel, never against a real configuration"
        );
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "cw-rst-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, SeqCst)
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let environment = RouteEnvironment {
            home: root.join("home"),
            config: root.join("config"),
            state: root.join("state"),
            routing_override: None,
        };
        for dir in [
            environment.home.clone(),
            environment.config.join("cortex"),
            environment.state.join(format!("cortex/catalog/{CONN}")),
            environment.state.join("cortex/quota"),
            root.join("credentials"),
        ] {
            crate::local::private_tree(&dir).unwrap();
        }
        let mut launch = crate::LaunchSpec::bare();
        launch.dev_config = Some(environment.config.clone());
        let config = crate::Config {
            runtime_dir: root.join("run"),
            state_dir: root.join("workspace"),
            allowed_root: root.clone(),
            launch,
            request_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_millis(100),
            event_capacity: 16,
        };
        let f = Self {
            root,
            config,
            environment,
        };
        f.routes();
        f.seed_expired_covering_credits();
        f
    }
    fn write(&self, path: PathBuf, value: &Value) {
        fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    /// One configured Codex connection with one observed model, and the policy that
    /// enables it.
    fn routes(&self) {
        let mut record = json!({"id":CONN,"engine":"codex-acp","provider":"fixture",
            "endpoint":null,"launch_command":["/bin/true"],"auth_mode":"native_account",
            "qualified":true,"state":"configured",
            "credential_ref":{"kind":"engine_native_dir","path":self.root.join("credentials"),"owned":false},
            "max_concurrent_sessions":4});
        let fingerprint = Sha256::digest(
            serde_json::to_vec(
                &json!({"engine":record["engine"],"provider":record["provider"],
                "endpoint":record["endpoint"],"launch_command":record["launch_command"]}),
            )
            .unwrap(),
        );
        record["approved_fingerprint"] = json!(format!("{fingerprint:x}"));
        let folder = self.environment.config.join("cortex");
        self.write(
            folder.join("connections.json"),
            &json!({"schema_version":1,"connections":{CONN:record}}),
        );
        self.write(
            folder.join("routing.json"),
            &json!({"model_policy_version":2,"enabled":{"codex-acp":["sol"]},
                "models":{"codex-acp":{"auto":["sol"],"tiers":{"sol":["light","standard","deep"]},
                    "policy":{"sol":{"request_names":["sol"],"preferred_for":["review"]}}}},
                "pin":{}}),
        );
        let mut pairs: Vec<(String, String)> = ["low", "medium", "high", "xhigh"]
            .iter()
            .map(|e| ("thought_level".to_owned(), (*e).to_owned()))
            .collect();
        pairs.sort();
        let id = catalog_route_id(
            &json!("codex-acp"),
            &json!(CONN),
            &json!("sol"),
            pairs.clone(),
        );
        self.write(
            self.environment
                .state
                .join(format!("cortex/catalog/{CONN}/cs_fixture.json")),
            &json!({"snapshot_id":"cs_fixture","unavailable_reason":null,"entries":[{
                "route":{"id":id,"engine":"codex-acp","connection_id":CONN,"model":"sol",
                    "supported_parameters":pairs},
                "connection_id":CONN,"catalog_snapshot_id":"cs_fixture",
                "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                    "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}}]}),
        );
    }
    /// A covered 100% plan whose last authenticated read is 1000 s old: it would
    /// cover the route if it were young enough: it counts as unknown, and only the
    /// background pass can renew it.
    fn seed_expired_covering_credits(&self) {
        let at = system_now() - 1000.0;
        let response = json!({"id":2,"result":{"rateLimits":{"limitId":"codex",
            "primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":4102444800i64},
            "credits":{"hasCredits":true,"unlimited":true,"balance":null}}}});
        let outcome = usage::refresh(&self.environment.state, CONN, at, || {
            usage::parse_codex(&response, at)
        })
        .unwrap();
        assert_eq!(outcome, usage::Refresh::Checked { ok: true });
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn system_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// A provider that holds its read of the connection until it is released.
struct Held {
    state: PathBuf,
    started: AtomicUsize,
    /// Reads that did not run on the background pass's own thread.
    foreign: AtomicUsize,
    released: (Mutex<bool>, Condvar),
}
impl Held {
    fn release(&self) {
        *self.released.0.lock().unwrap() = true;
        self.released.1.notify_all();
    }
}
impl credit_renewal::Renewer for Held {
    fn connections(&self) -> Vec<String> {
        vec![CONN.to_owned()]
    }
    fn due(&self, id: &str) -> bool {
        !usage::checked_recently(&self.state, id, system_now())
    }
    fn read(&self, _: &str, _: &std::sync::atomic::AtomicBool) {
        if std::thread::current().name() != Some("credit-renewal") {
            self.foreign.fetch_add(1, SeqCst);
        }
        self.started.fetch_add(1, SeqCst);
        let guard = self.released.0.lock().unwrap();
        let _ = self
            .released
            .1
            .wait_timeout_while(guard, Duration::from_secs(10), |released| !*released);
    }
}
/// Binds `held` for the fixture's state root and releases and unbinds it on drop.
struct Bound(Arc<Held>, PathBuf);
impl Drop for Bound {
    fn drop(&mut self) {
        self.0.release();
        credit_renewal::unbind(&self.1);
    }
}
/// The provider is in flight and held: the connection that would decide a route is
/// being read by the background pass.
fn hold_provider(f: &Fixture) -> Bound {
    let held = Arc::new(Held {
        state: f.environment.state.clone(),
        started: AtomicUsize::new(0),
        foreign: AtomicUsize::new(0),
        released: (Mutex::new(false), Condvar::new()),
    });
    credit_renewal::bind(&f.environment.state, held.clone());
    assert!(credit_renewal::request(&f.environment.state));
    let deadline = Instant::now() + Duration::from_secs(5);
    while held.started.load(SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the read never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    Bound(held, f.environment.state.clone())
}

/// The Settings read is a projection: with the relevant provider held it answers at
/// once, from what the cache holds.
#[test]
fn the_settings_read_never_waits_for_a_held_provider() {
    let f = Fixture::new();
    let bound = hold_provider(&f);
    let mut view = json!({"config":{"files":{"missing":[]}}});
    let began = Instant::now();
    auxiliary_models::project(&f.environment, &mut view);
    assert!(
        began.elapsed() < Duration::from_millis(1000),
        "the Settings read waited {:?}",
        began.elapsed()
    );
    assert!(view["config"]["auxiliaryModels"]["options"].is_array());
    assert!(view["config"]["auxiliaryModels"]["problem"].is_null());
    // The automatic route is projected from the cache although the provider that
    // would renew its expired credits is still held.
    assert_eq!(
        view["config"]["auxiliaryModels"]["automatic"]["model"], "sol",
        "{view}"
    );
    assert_eq!(
        bound.0.started.load(SeqCst),
        1,
        "no second read was started"
    );
    assert_eq!(
        bound.0.foreign.load(SeqCst),
        0,
        "the projection read no provider"
    );
}

/// The Settings save validates a changed choice with the resolver while it holds the
/// owner-configuration lock: that must neither wait for the held provider nor keep a
/// second writer from the lock. A real second writer asks for the lock while the save
/// runs and gets it at once; the provider is still held when both are done.
#[test]
fn a_settings_save_never_holds_the_owner_lock_across_a_held_provider() {
    let f = Fixture::new();
    let bound = hold_provider(&f);
    let choice = json!({"engine":"codex-acp","model":"sol","effort":"low"});
    let params = json!({"surface":"auxiliary_models","value":{"commit":choice},
        "tokens":{"auxiliary_models":"absent"}});
    let folder = f.environment.config.join("cortex");
    let accepts = |_: &RouteEnvironment, choice: &Value| {
        RouteResolver::load_machine(f.environment.clone())
            .ok()
            .is_some_and(|resolver| resolver.accepts_auxiliary_choice(choice))
    };
    let (saved, saved_in, second_in) = std::thread::scope(|scope| {
        let second = scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            let began = Instant::now();
            let _lock = owner_lock(&folder).unwrap();
            began.elapsed()
        });
        let began = Instant::now();
        let saved = auxiliary_models::save_with(&f.config, &params, accepts);
        (saved, began.elapsed(), second.join().unwrap())
    });
    assert!(
        saved_in < Duration::from_millis(1500),
        "the save waited {saved_in:?}"
    );
    assert!(
        second_in < Duration::from_millis(1500),
        "the second writer waited {second_in:?} for the owner lock"
    );
    // Whatever the validation found, it answered from the cache.
    assert!(
        saved.is_ok()
            || saved
                .as_ref()
                .is_err_and(|e| e.code == "auxiliary_route_unavailable"),
        "{:?}",
        saved.err().map(|e| e.code)
    );
    assert_eq!(
        bound.0.started.load(SeqCst),
        1,
        "no second read was started"
    );
    assert_eq!(bound.0.foreign.load(SeqCst), 0, "the save read no provider");
}

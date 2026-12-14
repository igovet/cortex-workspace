//! Regression tests for the seeded native browser's Settings read.
//!
//! The seeded capture runner may call machine.call config.read so screenshots show
//! the real Settings view, but it must not start any catalogue or usage refresh,
//! because those can run engine tools. These tests pin the allow-list, the passive
//! route selection, and the passive read's own no-refresh result. Every other
//! write or engine-starting call stays refused, and the non-seeded path is unchanged.
use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "cw-seeded-native-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(base: &Path) -> crate::Config {
    let owner = base.join("config/cortex");
    std::fs::create_dir_all(&owner).unwrap();
    std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut launch = crate::LaunchSpec::bare();
    launch.dev_config = Some(base.join("config"));
    crate::Config {
        runtime_dir: base.join("run"),
        state_dir: base.join("state"),
        allowed_root: base.to_path_buf(),
        launch,
        request_timeout: std::time::Duration::from_secs(5),
        shutdown_timeout: std::time::Duration::from_millis(100),
        event_capacity: 16,
    }
}

fn machine_call(op: &str) -> bool {
    crate::seeded_native_request("machine.call", &json!({ "op": op }))
}

#[test]
fn seeded_native_config_read_is_allowed_and_writes_are_refused() {
    assert!(
        machine_call("config.read"),
        "the seeded browser reads Settings"
    );
    for op in [
        "config.action",
        "config.save",
        "config.mcp.discover",
        "config.mcp.marketplace.install",
        "engine.connection",
        "project.config.save",
    ] {
        assert!(!machine_call(op), "{op} must stay refused in seeded mode");
    }
    assert!(
        !crate::seeded_native_request("machine.call", &json!({})),
        "a machine call without an op is not admitted"
    );
    assert!(
        !crate::seeded_native_request("workspace", &json!({ "operation": "config.action" })),
        "no other surface admits a Settings write in seeded mode"
    );
}

#[test]
fn seeded_native_config_read_uses_the_passive_route() {
    use crate::machine::seeded_native_passive_settings;

    assert!(seeded_native_passive_settings(true, "config.read"));
    for op in ["config.action", "config.save", "config.mcp.discover"] {
        assert!(
            !seeded_native_passive_settings(true, op),
            "{op} must not take the passive Settings route"
        );
    }
    // Outside seeded mode the ordinary machine path stays selected, unchanged.
    assert!(!seeded_native_passive_settings(false, "config.read"));
    assert!(!seeded_native_passive_settings(false, "config.action"));
}

#[test]
fn seeded_native_config_read_starts_no_catalogue_refresh() {
    let scratch = Scratch::new();
    let config = config(&scratch.0);
    let view: Value = crate::machine::seeded_native_config_read(&config)
        .expect("the seeded browser reads the real Settings view");

    // The refreshing read returns the live catalogue-refresh status from its
    // ensure call; only the passive branch returns this empty sentinel, so the
    // value in the reply is direct evidence that no refresh was asked for.
    assert_eq!(
        view["catalogueRefresh"],
        json!({ "running": false, "failed": [] }),
        "the seeded Settings read must not start a catalogue refresh"
    );
    // The passive branch also skips the usage refresh: the same single
    // if-refreshing guard in config_read.rs covers both starts, and nothing in
    // the reply names a running or failed usage pass.
    assert!(
        view.get("machineName").is_some(),
        "the real Settings view is returned"
    );
}

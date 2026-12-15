//! Disposable owner settings only: no account files, host registry, engines or paid calls.
#[path = "support/hermetic.rs"]
mod hermetic;
use cortex_core::CoreError;
use serde_json::{json, Value};
use std::{
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
use workspace_service::native_routes::{RouteEnvironment, RouteResolver};

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
struct Fixture {
    base: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "native-routes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        for path in [
            "",
            "home",
            "config",
            "config/cortex",
            "state",
            "state/cortex",
            "state/cortex/catalog",
            "state/cortex/catalog/cn_fixture",
            "project",
            "project/.cortex-dev",
            "credentials",
        ] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join(path))
                .unwrap();
        }
        let f = Self { base };
        f.write(
            "config/cortex/connections.json",
            &json!({"schema_version":1,"connections":{
            "cn_fixture":f.record()}}),
        );
        f.write("config/cortex/routing.json", &f.rules());
        f.write(
            "config/cortex/defaults.json",
            &json!({"defaults":{"coordinator":{
            "engine":"codex-acp","model":"fixture-model","parameters":{}}}}),
        );
        f.write(
            "state/cortex/catalog/cn_fixture/cs_fixture.json",
            &f.snapshot("cs_fixture"),
        );
        f
    }
    fn record(&self) -> Value {
        let mut r = json!({"id":"cn_fixture","engine":"codex-acp","provider":"fixture","endpoint":null,
            "launch_command":["/bin/true"],"auth_mode":"native_account","qualified":true,"state":"configured",
            "credential_ref":{"kind":"engine_native_dir","path":self.base.join("credentials"),"owned":false},
            "max_concurrent_sessions":4});
        Self::approve(&mut r);
        r
    }
    fn approve(r: &mut Value) {
        r["approved_fingerprint"]=json!(digest(&serde_json::to_vec(&json!({
            "engine":r["engine"],"provider":r["provider"],"endpoint":r["endpoint"],"launch_command":r["launch_command"]
        })).unwrap()));
    }
    fn rules(&self) -> Value {
        json!({"model_policy_version":2,"enabled":{"codex-acp":["fixture-model"]},
        "models":{"codex-acp":{"auto":["fixture-model"],"tiers":{"fixture-model":["light","standard"]}}},
        "pin":{"general":"codex-acp/fixture-model"}})
    }
    fn snapshot(&self, id: &str) -> Value {
        let mut route = json!({"engine":"codex-acp","connection_id":"cn_fixture","model":"fixture-model",
            "supported_parameters":[["thought_level","high"]]});
        let hash = digest(&serde_json::to_vec(&route).unwrap());
        route["id"] = json!(format!("xr_{}", &hash[..24]));
        json!({"snapshot_id":id,"unavailable_reason":null,"entries":[{
            "route":route,"connection_id":"cn_fixture","catalog_snapshot_id":id,
            "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}
        }]})
    }
    fn write(&self, path: &str, value: &Value) {
        let path = self.base.join(path);
        std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    fn environment(&self) -> RouteEnvironment {
        RouteEnvironment {
            home: self.base.join("home"),
            config: self.base.join("config"),
            state: self.base.join("state"),
            routing_override: None,
        }
    }
    fn load(&self) -> Result<RouteResolver, CoreError> {
        RouteResolver::load(
            &self.base.join("project"),
            &self.base.join("project/.cortex-dev"),
            self.environment(),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).unwrap();
    }
}
fn code<T>(value: Result<T, CoreError>) -> String {
    match value {
        Ok(_) => panic!("expected refusal"),
        Err(e) => e.code().into(),
    }
}
#[test]
fn exact_portable_and_saved_coordinator_binding_and_native_argv() {
    let f = Fixture::new();
    let selected = f.load().unwrap().coordinator().unwrap();
    assert_eq!(selected.connection(), "cn_fixture");
    assert_eq!(selected.model(), "fixture-model");
    let launch = selected.launch(&f.base.join("project")).unwrap();
    assert_eq!(
        launch.executable,
        Path::new("/bin/true").canonicalize().unwrap()
    );
    assert!(launch.args.is_empty());
    assert_eq!(launch.native_home, f.base.join("home"));
    f.write(
        "config/cortex/defaults.json",
        &json!({"defaults":{
        "route_connection_id":"cn_fixture","route_model":"fixture-model",
        "route_id":"obsolete","parameters":{"thought_level":"high"}}}),
    );
    let selected = f.load().unwrap().coordinator().unwrap();
    assert_eq!(selected.parameters["thought_level"], "high");
    assert_ne!(selected.route_id(), "obsolete");
}
#[test]
fn task_effort_inherits_settings_and_ignores_legacy_sentinels() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = Fixture::new();
    let mut snapshot = f.snapshot("cs_fixture");
    let route = &mut snapshot["entries"][0]["route"];
    route.as_object_mut().unwrap().remove("id");
    route["supported_parameters"] = json!([
        ["thought_level", "default"],
        ["thought_level", "high"],
        ["thought_level", "low"],
        ["thought_level", "medium"]
    ]);
    route["id"] = json!(format!(
        "xr_{}",
        &digest(&serde_json::to_vec(route).unwrap())[..24]
    ));
    f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &snapshot);
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    for (stored, expected) in [("high", "high"), ("default", "medium"), ("", "medium")] {
        let mut parameters = json!({});
        if !stored.is_empty() {
            parameters["thought_level"] = json!(stored);
        }
        f.write(
            "config/cortex/defaults.json",
            &json!({"defaults":{"coordinator":{
                "engine":"codex-acp","model":"fixture-model","parameters":parameters
            }}}),
        );
        for effort in [Value::Null, json!(""), json!("default")] {
            let settings = json!({"effort":effort});
            let selected = provider.task_route(&root, &settings).unwrap();
            assert_eq!(selected.parameters["thought_level"], expected);
            let pin = provider.coordinator_pin(&root, &settings).unwrap().unwrap();
            let pinned = provider.pinned_route(&root, &pin, Some("default")).unwrap();
            assert_eq!(pinned.parameters["thought_level"], expected);
        }
        let options = provider.options(&root, &json!({}));
        let thought = options
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "thought_level")
            .unwrap();
        assert_eq!(thought["currentValue"], expected);
        let values: Vec<_> = thought["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, ["low", "medium", "high"]);
    }
}

#[test]
fn per_task_model_and_effort_require_existing_exact_eligible_catalog_values() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = Fixture::new();
    let mut rules = f.rules();
    rules["pin"] = json!({"*":"codex-acp/fixture-model:high"});
    rules["enabled"]["codex-acp"] = json!(["fixture-model", "fixture-other"]);
    rules["models"]["codex-acp"]["tiers"]["fixture-other"] = json!(["standard"]);
    f.write("config/cortex/routing.json", &rules);
    let mut snapshot = f.snapshot("cs_fixture");
    // This test also writes owner settings, which requires a complete registry record.
    let id = "cn_000000000001";
    std::fs::rename(
        f.base.join("state/cortex/catalog/cn_fixture"),
        f.base.join(format!("state/cortex/catalog/{id}")),
    )
    .unwrap();
    let mut record = f.record();
    record["id"] = json!(id);
    record["name"] = json!("Fixture");
    record["key_kind"] = Value::Null;
    record["created_at"] = json!("2026-11-12T00:00:00Z");
    record["updated_at"] = record["created_at"].clone();
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1, "connections":{id:record}}),
    );
    let first = &mut snapshot["entries"][0];
    first["connection_id"] = json!(id);
    first["route"]["connection_id"] = json!(id);
    first["route"].as_object_mut().unwrap().remove("id");
    first["route"]["id"] = json!(format!(
        "xr_{}",
        &digest(&serde_json::to_vec(&first["route"]).unwrap())[..24]
    ));
    let mut other = snapshot["entries"][0].clone();
    other["route"]["model"] = json!("fixture-other");
    other["route"].as_object_mut().unwrap().remove("id");
    other["route"]["id"] = json!(format!(
        "xr_{}",
        &digest(&serde_json::to_vec(&other["route"]).unwrap())[..24]
    ));
    snapshot["entries"].as_array_mut().unwrap().push(other);
    f.write(
        &format!("state/cortex/catalog/{id}/cs_fixture.json"),
        &snapshot,
    );
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    // The real task composer submits routeId, not the display model name.
    let settings = json!({"model":snapshot["entries"][1]["route"]["id"],"effort":"high","mode":"guarded","language":"ru"});
    let selected = provider
        .task_route(&f.base.join("project"), &settings)
        .unwrap();
    assert_eq!(selected.model, "fixture-other");
    assert_eq!(selected.parameters["thought_level"], "high");
    let mut invalid = settings.clone();
    invalid["effort"] = json!("invented");
    assert_eq!(
        code(provider.task_route(&f.base.join("project"), &invalid)),
        "unsupported_dependent_setting"
    );
    // The project narrows routing away from the portable owner default.
    let root = f.base.join("project");
    let channel = workspace_protocol::channel::current();
    let directory = if channel.is_dev() {
        ".cortex-dev"
    } else {
        ".cortex"
    };
    if !channel.is_dev() {
        std::fs::create_dir(root.join(directory)).unwrap();
    }
    let project_routing = format!("project/{directory}/routing.json");
    rules["deny"] = json!(["codex-acp/fixture-model"]);
    f.write(&project_routing, &rules);
    assert_eq!(
        code(provider.route(&root, "orchestrator")),
        "portable_coordinator_unavailable"
    );
    let pinned = provider.coordinator_pin(&root, &settings).unwrap().unwrap();
    assert_eq!(
        provider.pinned_route(&root, &pinned, None).unwrap().model,
        "fixture-other"
    );

    let mut inherited = settings.clone();
    inherited["effort"] = json!("");
    assert!(provider
        .persist_default_route(&root, &json!({}), &inherited, "model")
        .unwrap());
    assert_eq!(
        provider.route(&root, "orchestrator").unwrap().parameters["thought_level"],
        "high"
    );

    rules["deny"] = json!(["codex-acp/*"]);
    f.write(&project_routing, &rules);
    assert_eq!(
        code(provider.task_route(&root, &settings)),
        "native_task_route_unavailable"
    );
}
/// Every session the route provider starts (coordinator here; workers,
/// review, verification and planning use the same path) pins the native Codex
/// launcher for an install-shaped codex-acp launch, so App Server gets
/// non-persistent project trust and never writes the owner's config.toml.
/// The launcher is written, or an unlocatable bundled Codex refused, only
/// when the engine starts: resolving the route itself has no effect.
#[test]
fn codex_sessions_pin_the_native_launcher_and_other_launches_stay_unchanged() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = Fixture::new();
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let project = f.base.join("project");
    // Not install-shaped (a fake-engine double): launched unchanged, as in Python.
    let route = provider.route(&project, "orchestrator").unwrap();
    assert!(route.launch.codex_launcher.is_none());
    assert!(!route
        .launch
        .launch_environment()
        .unwrap()
        .contains_key("CODEX_PATH"));
    let base = f.base.canonicalize().unwrap();
    let modules = base.join("engines/node_modules");
    let package = modules.join("@agentclientprotocol/codex-acp");
    let binary = modules.join("@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex");
    for (path, body, mode) in [
        (
            package.join("package.json"),
            r#"{"version":"1.12.0","bin":{"codex-acp":"dist/index.js"}}"#,
            0o600,
        ),
        (package.join("dist/index.js"), "// fixture", 0o600),
        (
            modules.join("@openai/codex/package.json"),
            r#"{"version":"0.164.0"}"#,
            0o600,
        ),
        (binary.clone(), "#!/bin/sh\nexit 1\n", 0o700),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let mut record = f.record();
    record["launch_command"] = json!(["/bin/true", package.join("dist/index.js")]);
    Fixture::approve(&mut record);
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1,"connections":{"cn_fixture":record}}),
    );
    let route = provider.route(&project, "orchestrator").unwrap();
    let home = f
        .base
        .join("state/cortex/connections/cn_fixture/codex-home");
    assert!(!home.exists(), "route resolution wrote launcher state");
    let environment = route.launch.launch_environment().unwrap();
    let launcher = PathBuf::from(&environment["CODEX_PATH"]);
    assert_eq!(environment["NO_BROWSER"], "1");
    assert!(launcher.starts_with(
        f.base
            .join("state/cortex/connections/cn_fixture/codex-home")
    ));
    let body = workspace_service::native_codex_runtime::artifact(
        &std::env::current_exe().unwrap(),
        &binary,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&launcher).unwrap(), body);
    assert_eq!(
        std::fs::metadata(&launcher).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Repeated launches reuse the same content-addressed artifact.
    let again = provider.route(&project, "orchestrator").unwrap();
    assert_eq!(
        again.launch.launch_environment().unwrap()["CODEX_PATH"],
        environment["CODEX_PATH"]
    );
    // An install-shaped launch whose bundled Codex is missing never starts
    // unguarded, while route selection itself is unaffected.
    std::fs::remove_file(&binary).unwrap();
    let route = provider.route(&project, "orchestrator").unwrap();
    assert!(route.launch.launch_environment().is_err());
}
#[test]
fn providers_are_worker_only_and_deny_wins_over_a_pin() {
    let f = Fixture::new();
    let mut rules = f.rules();
    rules["providers"] = json!(["claude-agent-acp"]);
    f.write("config/cortex/routing.json", &rules);
    assert!(f.load().unwrap().coordinator().is_ok());
    assert_eq!(
        code(f.load().unwrap().worker("worker-general")),
        "pinned_route_unavailable"
    );
    rules["providers"] = json!(["codex-acp"]);
    rules["deny"] = json!(["codex-acp/*"]);
    f.write("config/cortex/routing.json", &rules);
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    assert_eq!(
        code(f.load().unwrap().worker("worker-general")),
        "pinned_route_unavailable"
    );
}
#[test]
fn first_existing_policy_is_not_merged_and_malformed_does_not_fall_through() {
    let f = Fixture::new();
    let mut rules = f.rules();
    rules["enabled"] = json!({});
    f.write("project/.cortex-dev/routing.json", &rules);
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    std::fs::write(f.base.join("project/.cortex-dev/routing.json"), b"{").unwrap();
    assert_eq!(code(f.load()), "native_route_settings_invalid");
}
#[test]
fn explicit_override_precedes_user_policy_and_project_precedes_override() {
    let f = Fixture::new();
    let mut r = f.rules();
    r["deny"] = json!(["fixture-model"]);
    f.write("override.json", &r);
    let mut env = f.environment();
    env.routing_override = Some(f.base.join("override.json"));
    let load = || {
        RouteResolver::load(
            &f.base.join("project"),
            &f.base.join("project/.cortex-dev"),
            env.clone(),
        )
    };
    assert_eq!(
        code(load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    f.write("project/.cortex-dev/routing.json", &f.rules());
    assert!(load().unwrap().coordinator().is_ok());
}
#[test]
fn refusing_provider_ignores_configured_project_and_auxiliary_routes() {
    use workspace_service::native_runtime::{NativeRoutes, UnqualifiedRoutes};

    let f = Fixture::new();
    f.write("project/.cortex-dev/routing.json", &f.rules());
    assert!(f.load().unwrap().coordinator().is_ok());
    let root = f.base.join("project");
    let routes = UnqualifiedRoutes;
    assert_eq!(
        code(routes.task_route(&root, &json!({"model":"fixture-model"}))),
        "native_route_authorization_unavailable"
    );
    assert_eq!(
        code(routes.pinned_route(&root, &json!({}), None)),
        "native_route_authorization_unavailable"
    );
    assert_eq!(
        code(routes.classification_route(&root)),
        "no_auxiliary_route"
    );
    assert_eq!(
        code(routes.question_translation_route(&root)),
        "no_auxiliary_route"
    );
}

#[test]
fn missing_policy_version_and_invalid_automatic_tiers_fail_closed() {
    let f = Fixture::new();
    f.write("config/cortex/routing.json", &json!({}));
    assert_eq!(code(f.load()), "model_policy_migration_required");
    let mut r = f.rules();
    r["models"]["codex-acp"]["tiers"] = json!({});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(code(f.load()), "policy_missing");
}
#[test]
fn exact_role_then_alias_then_wildcard_and_observed_parameter_bundle() {
    let f = Fixture::new();
    let mut r = f.rules();
    r["pin"] = json!({"worker-general":"codex-acp/fixture-model:high",
        "general":"codex-acp/absent","*":"codex-acp/absent"});
    f.write("config/cortex/routing.json", &r);
    let s = f.load().unwrap().worker("worker-general").unwrap();
    assert_eq!(s.parameters["thought_level"], "high");
    r["pin"] = json!({"general":"codex-acp/fixture-model:unsupported"});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        code(f.load().unwrap().worker("worker-general")),
        "pinned_effort_unavailable"
    );
    f.write("config/cortex/defaults.json",&json!({"defaults":{"coordinator":{
        "engine":"codex-acp","model":"fixture-model","parameters":{"thought_level":"high","mode":"absent"}}}}));
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "unsupported_dependent_setting"
    );
}
#[test]
fn automatic_ranking_and_configured_effort_policy_are_supported() {
    let f = Fixture::new();
    let mut r = f.rules();
    r["pin"] = json!({});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        f.load().unwrap().worker("worker-general").unwrap().model(),
        "fixture-model"
    );
    r["pin"] = json!({"*":"codex-acp/fixture-model"});
    r["models"]["codex-acp"]["policy"] = json!({"fixture-model":{"max_effort":"high"}});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        f.load()
            .unwrap()
            .worker("worker-general")
            .unwrap()
            .parameters["thought_level"],
        "high"
    );
}
#[test]
fn changed_command_is_not_owner_approved_and_relative_paths_have_no_project_fallback() {
    let f = Fixture::new();
    let mut r = f.record();
    r["launch_command"] = json!(["/bin/false"]);
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1,"connections":{"cn_fixture":r}}),
    );
    assert_eq!(code(f.load()), "untrusted_project_override");
    r["launch_command"] = json!(["./true"]);
    Fixture::approve(&mut r);
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1,"connections":{"cn_fixture":r}}),
    );
    assert_eq!(
        code(
            f.load()
                .unwrap()
                .coordinator()
                .unwrap()
                .launch(&f.base.join("project"))
        ),
        "native_route_executable_unavailable"
    );
}
#[test]
fn no_seed_auth_required_wrong_binding_or_forged_route_can_be_selected() {
    let f = Fixture::new();
    for source in ["seed", "manual"] {
        let mut s = f.snapshot("cs_fixture");
        s["entries"][0]["evidence"]["catalog_obtained"]["source"] = json!(source);
        f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &s);
        assert_eq!(
            code(f.load().unwrap().coordinator()),
            "portable_coordinator_unavailable"
        );
    }
    let mut s = f.snapshot("cs_fixture");
    s["entries"][0]["evidence"]["authorization_required"] = json!({"source":"observation"});
    f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &s);
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    for key in ["connection_id", "catalog_snapshot_id"] {
        let mut s = f.snapshot("cs_fixture");
        s["entries"][0][key] = json!("wrong");
        f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &s);
        assert_eq!(code(f.load()), "invalid_catalog_snapshot");
    }
    let mut s = f.snapshot("cs_fixture");
    s["entries"][0]["route"]["id"] = json!("xr_forged");
    f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &s);
    assert_eq!(code(f.load()), "invalid_catalog_snapshot");
}
#[test]
fn newest_placeholder_does_not_hide_a_genuine_snapshot_but_withdrawal_does() {
    let f = Fixture::new();
    // Explicit mtimes, no sleeps or filesystem timestamp-resolution assumption.
    let set_newest = |p: &str| {
        let file = std::fs::File::open(f.base.join(p)).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10)),
        )
        .unwrap();
    };
    f.write(
        "state/cortex/catalog/cn_fixture/cs_new.json",
        &json!({
        "snapshot_id":"cs_new","entries":[],"unavailable_reason":"unrelated_connection"}),
    );
    set_newest("state/cortex/catalog/cn_fixture/cs_new.json");
    assert!(f.load().unwrap().coordinator().is_ok());
    f.write(
        "state/cortex/catalog/cn_fixture/cs_new.json",
        &json!({
        "snapshot_id":"cs_new","entries":[],"unavailable_reason":"no_models_observed"}),
    );
    set_newest("state/cortex/catalog/cn_fixture/cs_new.json");
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
}
#[test]
fn private_registry_refuses_public_modes_symlinks_and_hardlinks() {
    let f = Fixture::new();
    let path = f.base.join("config/cortex/connections.json");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code(f.load()), "native_route_settings_unreadable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::hard_link(&path, f.base.join("hardlink")).unwrap();
    assert_eq!(code(f.load()), "native_route_settings_unreadable");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(f.base.join("hardlink"), &path).unwrap();
    assert_eq!(code(f.load()), "native_route_settings_unreadable");
}
#[test]
fn missing_credential_directory_and_non_native_auth_have_no_launch_fallback() {
    let f = Fixture::new();
    let mut r = f.record();
    r["credential_ref"]["path"] = json!(f.base.join("missing"));
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1,"connections":{"cn_fixture":r}}),
    );
    assert_eq!(
        code(
            f.load()
                .unwrap()
                .coordinator()
                .unwrap()
                .launch(&f.base.join("project"))
        ),
        "authorization_required"
    );
    r["auth_mode"] = json!("api_key");
    f.write(
        "config/cortex/connections.json",
        &json!({"schema_version":1,"connections":{"cn_fixture":r}}),
    );
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
}
#[test]
fn missing_effort_unknown_role_and_unsafe_parent_have_explicit_refusals() {
    let f = Fixture::new();
    assert_eq!(
        f.load()
            .unwrap()
            .worker("worker-general")
            .unwrap()
            .parameters["thought_level"],
        "high"
    );
    assert_eq!(
        code(f.load().unwrap().worker("worker-unknown")),
        "unknown_session_role"
    );
    std::fs::set_permissions(
        f.base.join("config/cortex"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_eq!(code(f.load()), "native_route_settings_unreadable");
}
#[test]
fn missing_first_run_roots_report_missing_policy_without_creating_files() {
    let f = Fixture::new();
    let mut environment = f.environment();
    environment.config = f.base.join("not-created-config");
    environment.state = f.base.join("not-created-state");
    assert_eq!(
        code(RouteResolver::load(
            &f.base.join("project"),
            &f.base.join("project/.cortex-dev"),
            environment.clone()
        )),
        "model_policy_migration_required"
    );
    assert!(!environment.config.exists());
    assert!(!environment.state.exists());
}
#[test]
fn configured_provider_qualifies_all_engine_argv_without_running_them() {
    use workspace_service::native_runtime::NativeRoutes;
    for engine in ["codex-acp", "claude-agent-acp", "opencode"] {
        let f = Fixture::new();
        let marker = f.base.join("should-not-exist");
        let executable = f.base.join("fake-engine");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let credentials = f.base.join("credentials/opencode");
        std::fs::create_dir(&credentials).unwrap();
        let mut record = f.record();
        record["engine"] = json!(engine);
        record["launch_command"] = json!([executable]);
        record["credential_ref"]["path"] = json!(if engine == "opencode" {
            credentials
        } else {
            f.base.join("credentials")
        });
        Fixture::approve(&mut record);
        f.write(
            "config/cortex/connections.json",
            &json!({"schema_version":1,"connections":{"cn_fixture":record}}),
        );
        let mut snapshot = f.snapshot("cs_fixture");
        snapshot["entries"][0]["route"]["engine"] = json!(engine);
        snapshot["entries"][0]["route"]
            .as_object_mut()
            .unwrap()
            .remove("id");
        let hash = digest(&serde_json::to_vec(&snapshot["entries"][0]["route"]).unwrap());
        snapshot["entries"][0]["route"]["id"] = json!(format!("xr_{}", &hash[..24]));
        f.write("state/cortex/catalog/cn_fixture/cs_fixture.json", &snapshot);
        f.write("config/cortex/defaults.json",&json!({"defaults":{"coordinator":{"engine":engine,"model":"fixture-model"},"parameters":{}}}));
        f.write(
            "config/cortex/routing.json",
            &json!({"model_policy_version":2,"enabled":{engine:["fixture-model"]},
            "models":{engine:{"auto":["fixture-model"],"tiers":{"fixture-model":"standard"},
                "policy":{"fixture-model":{"preferred_for":["review"]}}}},
            "pin":{"*":format!("{engine}/fixture-model:high")}}),
        );
        let provider = workspace_service::native_routes::ConfiguredRoutes {
            environment: f.environment(),
            relay: PathBuf::from("/bin/true"),
        };
        for role in ["orchestrator", "worker-general", "worker-code-reviewer"] {
            let route = provider.route(&f.base.join("project"), role).unwrap();
            assert_eq!(route.launch.engine.name(), engine);
            assert_eq!(route.launch.executable, executable);
            assert!(!marker.exists(), "offline qualification executed an engine");
        }
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            code(provider.route(&f.base.join("project"), "orchestrator")),
            "native_route_executable_unavailable"
        );
        assert!(!marker.exists());
    }
}
#[test]
fn loader_does_not_create_or_rewrite_configuration_or_catalogs() {
    let f = Fixture::new();
    let paths = [
        "config/cortex/connections.json",
        "config/cortex/routing.json",
        "config/cortex/defaults.json",
        "state/cortex/catalog/cn_fixture/cs_fixture.json",
    ];
    let before: Vec<_> = paths
        .iter()
        .map(|p| std::fs::read(f.base.join(p)).unwrap())
        .collect();
    assert!(f.load().unwrap().coordinator().is_ok());
    for (p, b) in paths.iter().zip(before) {
        assert_eq!(std::fs::read(f.base.join(p)).unwrap(), b);
    }
    assert_eq!(
        std::fs::read_dir(f.base.join("project/.cortex-dev"))
            .unwrap()
            .count(),
        0
    );
}

// Ports of the route-menu, model-policy, usage-tiebreak and recorded-consent cases.
impl Fixture {
    fn parity(&self) -> Value {
        let mut registry = json!({"schema_version":1,"connections":{}});
        let mut rules = json!({"model_policy_version":2,"enabled":{},"models":{},"pin":{}});
        self.routing_catalog(
            &mut registry,
            &mut rules,
            [
                (
                    "codex-acp",
                    "cn_fixture",
                    vec![
                        ("sol", json!(["standard", "deep"])),
                        ("luna", json!("light")),
                        ("astra", json!("flagship")),
                    ],
                ),
                (
                    "claude-agent-acp",
                    "cn_claude",
                    vec![
                        ("sonnet", json!(["standard", "deep"])),
                        ("opus", json!("flagship")),
                    ],
                ),
            ],
        );
        self.write("config/cortex/routing.json", &rules);
        rules
    }

    fn routing_catalog(
        &self,
        registry: &mut Value,
        rules: &mut Value,
        routes: [(&str, &str, Vec<(&str, Value)>); 2],
    ) {
        for (engine, id, models) in routes {
            let directory = self.base.join(format!("state/cortex/catalog/{id}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&directory)
                .unwrap();
            let mut record = self.record();
            record["id"] = json!(id);
            record["engine"] = json!(engine);
            Self::approve(&mut record);
            registry["connections"][id] = record;
            let mut snapshot =
                json!({"snapshot_id":"cs_fixture","entries":[],"unavailable_reason":null});
            for (model, tier) in models {
                if rules["enabled"].get(engine).is_none() {
                    rules["enabled"][engine] = json!([]);
                    rules["models"][engine] = json!({"auto":[],"tiers":{},"policy":{}});
                }
                rules["enabled"][engine]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(model));
                rules["models"][engine]["auto"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(model));
                rules["models"][engine]["tiers"][model] = tier;
                rules["models"][engine]["policy"][model] = json!({"request_names":[model]});
                let mut entry = self.snapshot("cs_fixture")["entries"][0].clone();
                entry["connection_id"] = json!(id);
                entry["route"] = json!({"engine":engine,"connection_id":id,"model":model,
                    "supported_parameters":[["thought_level","high"],["thought_level","low"],["thought_level","max"],["thought_level","medium"],["thought_level","ultra"],["thought_level","xhigh"]]});
                // The canonical identity sorts and deduplicates parameter pairs.
                entry["route"]["supported_parameters"]
                    .as_array_mut()
                    .unwrap()
                    .sort_by_key(Value::to_string);
                entry["route"]["id"] = json!(format!(
                    "xr_{}",
                    &digest(&serde_json::to_vec(&entry["route"]).unwrap())[..24]
                ));
                snapshot["entries"].as_array_mut().unwrap().push(entry);
            }
            self.write(
                &format!("state/cortex/catalog/{id}/cs_fixture.json"),
                &snapshot,
            );
        }
        self.write("config/cortex/connections.json", registry);
    }
    fn used(&self, id: &str, used: f64) {
        if id == "cn_fixture" {
            let day = self.base.join("credentials/sessions/2026/11/12");
            std::fs::create_dir_all(&day).unwrap();
            std::fs::write(day.join("rollout.jsonl"),json!({"payload":{"rate_limits":{"primary":{"used_percent":used,"resets_at":4102444800.0}}}}).to_string()).unwrap();
            return;
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(self.base.join("state/cortex/quota"))
            .unwrap();
        self.write(
            &format!("state/cortex/quota/{id}.json"),
            &json!({"seven_day":{"used":used,"resets_at":4102444800.0,"source":"event"}}),
        );
    }
    /// A Codex rollout limit line, optionally carrying a provider `credits` object.
    fn used_with_credits(&self, used: f64, credits: Option<Value>) {
        self.used_with_credits_at(used, credits, Some("2026-11-12T10:00:00.000Z"));
    }
    /// The same limit line with its own timestamp, or none at all (an untimed line
    /// observes nothing at any known time).
    fn used_with_credits_at(&self, used: f64, credits: Option<Value>, stamp: Option<&str>) {
        let day = self.base.join("credentials/sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        let mut limits = json!({"primary":{"used_percent":used,"resets_at":4102444800.0}});
        if let Some(credits) = credits {
            limits["credits"] = credits;
        }
        let mut line = json!({"payload":{"rate_limits":limits}});
        if let Some(stamp) = stamp {
            line["timestamp"] = json!(stamp);
        }
        std::fs::write(day.join("rollout.jsonl"), line.to_string()).unwrap();
    }
    fn task(&self, goal: &str) -> cortex_core::Store {
        self.task_with_owner(goal).0
    }
    fn task_with_owner(
        &self,
        goal: &str,
    ) -> (cortex_core::Store, cortex_core::ownership::OwnerEpoch) {
        use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, Store, StoreChannel};
        let store = Store::open(
            ProjectKey::new(self.base.join("project"), StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t_fixture", goal, "owner")
            .unwrap();
        store
            .write(|db| {
                cortex_core::routing::snapshot_tx(db, "t_fixture", &self.base.join("project"))?;
                Ok(())
            })
            .unwrap();
        (store, owner)
    }
    fn evidence(&self, store: &cortex_core::Store) -> cortex_core::routing::Evidence {
        store
            .read(|db| cortex_core::routing::evidence(db, "t_fixture", &self.base.join("project")))
            .unwrap()
    }
}
#[test]
fn preset_associates_the_sonnet_window_with_both_exact_sonnet_routes() {
    let preset: Value =
        serde_json::from_str(include_str!("../../../policy/model-settings-default.json")).unwrap();
    let routing = &preset["routing"];
    assert_eq!(routing["deny"], json!(["opencode/*"]));
    let claude = "claude-agent-acp";
    let models = routing["models"].as_object().unwrap();
    assert_eq!(
        routing["enabled"][claude],
        json!(["opus", "haiku", "sonnet"])
    );
    assert_eq!(
        models[claude]["auto"],
        json!(["opus", "fable", "claude-sonnet-5", "haiku", "sonnet"])
    );
    assert_eq!(
        models[claude]["tiers"]["claude-sonnet-5"],
        json!(["standard", "light"])
    );
    assert_eq!(
        models[claude]["policy"]["claude-sonnet-5"]["effort_floor"],
        "medium"
    );
    assert_eq!(
        models[claude]["policy"]["claude-sonnet-5"]["max_effort"],
        "xhigh"
    );
    assert_eq!(
        routing["quota_windows"][claude][1],
        json!({"window":"seven_day_sonnet","models":["sonnet","claude-sonnet-5"]})
    );
    assert_eq!(preset["language"], "ru");
    let auxiliary = json!({"engine":"codex-acp","model":"gpt-6-luna","effort":"low"});
    assert_eq!(
        preset["auxiliary_models"],
        json!({
            "title":auxiliary,"sprint_title":auxiliary,"commit":auxiliary,"squash":auxiliary,"push":auxiliary
        })
    );
    // This digest covers the complete portable asset, including priority
    // order within arrays and the disabled example tools.
    use sha2::{Digest, Sha256};
    assert_eq!(
        format!("{:x}", Sha256::digest(serde_json::to_vec(&preset).unwrap())),
        "ca326d0f314f09cb75356e4c697a2a33d7805d1f1ae68b5e83dec3c0b1d1c48e"
    );
    let flagship = json!({"flagship":{"min":"low","max":"xhigh"}});
    let other = json!({"deep":{"min":"high","max":"xhigh"},
        "standard":{"min":"medium","max":"high"},"light":{"min":"medium","max":"medium"}});
    assert_eq!(
        routing["coordinator_models"],
        json!([
            {"engine":claude,"model":"opus","tiers":flagship},
            {"engine":"codex-acp","model":"gpt-6.2-astra","tiers":flagship},
            {"engine":"codex-acp","model":"gpt-6.2-sol","tiers":other},
            {"engine":claude,"model":"sonnet","tiers":other},
        ])
    );
    assert_eq!(
        preset["coordinator"],
        json!({"engine":claude,"model":"opus","parameters":{"thought_level":"medium"}})
    );
    let mut frontend_design = Vec::new();
    for (engine, rules) in models {
        for (model, policy) in rules["policy"].as_object().unwrap() {
            if policy["preferred_for"].as_array().is_some_and(|kinds| {
                kinds
                    .iter()
                    .any(|kind| kind == "implementation_frontend_design")
            }) {
                frontend_design.push((engine.as_str(), model.as_str()));
            }
        }
    }
    assert_eq!(
        frontend_design,
        [(claude, "opus"), ("codex-acp", "gpt-6.2-astra")]
    );
}

#[test]
fn preset_routing_preferences_and_role_tiers_follow_complexity() {
    let f = Fixture::new();
    let preset: Value =
        serde_json::from_str(include_str!("../../../policy/model-settings-default.json")).unwrap();
    let mut registry = json!({"schema_version":1,"connections":{}});
    let mut fixture_policy = json!({"enabled":{},"models":{}});
    let models = |names: &[&'static str]| names.iter().map(|&name| (name, Value::Null)).collect();
    f.routing_catalog(
        &mut registry,
        &mut fixture_policy,
        [
            (
                "codex-acp",
                "cn_fixture",
                models(&[
                    "gpt-6-luna",
                    "gpt-6.2-sol",
                    "gpt-6.1-terra",
                    "gpt-6.2-astra",
                ]),
            ),
            (
                "claude-agent-acp",
                "cn_claude",
                models(&["haiku", "sonnet", "opus", "claude-sonnet-5"]),
            ),
        ],
    );
    f.write("config/cortex/routing.json", &preset["routing"]);
    f.write(
        "config/cortex/defaults.json",
        &json!({"defaults":{"coordinator":preset["coordinator"],"language":preset["language"]}}),
    );
    let resolver = f.load().unwrap();
    let evidence = Default::default();
    let coordinator = resolver.coordinator().unwrap();
    assert_eq!(coordinator.model(), "opus");
    assert_eq!(coordinator.parameters["thought_level"], "medium");
    let menu = resolver.menu(&evidence).unwrap();
    for tier in ["light", "standard"] {
        let models = menu["tiers"][tier].as_array().unwrap();
        assert!(models.iter().any(|route| route["model"] == "gpt-6-luna"));
        assert_eq!(
            models.iter().any(|route| route["model"] == "sonnet"),
            tier == "standard"
        );
        assert_eq!(
            models.iter().any(|route| route["model"] == "gpt-6.1-terra"),
            tier == "standard"
        );
        assert!(models
            .iter()
            .all(|route| route["model"] != "claude-sonnet-5"));
    }
    assert_eq!(
        menu["quota_window_policy"]["rules"]["claude-agent-acp"][1],
        json!({"window":"seven_day_sonnet","models":["sonnet","claude-sonnet-5"]})
    );
    for role in ["worker-general", "worker-explorer"] {
        assert_eq!(
            menu["roles"][role],
            json!({"low":"light","normal":"standard","high":"deep"})
        );
    }
    assert_eq!(menu["roles"].as_object().unwrap().len(), 2);
    for (complexity, tier) in [("low", "light"), ("normal", "standard"), ("high", "deep")] {
        let node = json!({"id":"inspect","role":"explorer","complexity":complexity,
            "competencies":["database"], "model":"auto"});
        let preview = resolver
            .previews(&json!({"tasks":[node.clone()]}), &evidence)
            .unwrap();
        let dispatch = resolver
            .choose("worker-explorer", &node, &evidence, false, None)
            .unwrap();
        assert_eq!(preview[0]["tier_now"], tier);
        assert_eq!(dispatch.decision["role_tier"], tier);
    }
    // Menu tiers alone do not exercise the retry dispatch path.
    for (complexity, normal, retry) in [
        ("low", "light", "standard"),
        ("normal", "standard", "deep"),
        ("high", "deep", "flagship"),
    ] {
        for (escalated, tier) in [(false, normal), (true, retry)] {
            let selected = resolver
                .choose(
                    "worker-explorer",
                    &json!({"complexity":complexity}),
                    &evidence,
                    escalated,
                    None,
                )
                .unwrap();
            assert_eq!(
                selected.decision["role_tier"], tier,
                "{complexity}/{escalated}"
            );
        }
    }
    for role in ["worker-technical-writer", "worker-qa-engineer"] {
        for (complexity, tier) in [("low", "light"), ("normal", "standard"), ("high", "deep")] {
            let selected = resolver
                .choose(
                    role,
                    &json!({"complexity":complexity}),
                    &evidence,
                    false,
                    None,
                )
                .unwrap();
            let decision = &selected.decision;
            assert_eq!(decision["role_tier"], tier);
            // The light pool's explicit testing preference applies to Luna.
            if role == "worker-qa-engineer" && tier == "light" {
                assert_eq!(selected.model(), "gpt-6-luna");
                assert_eq!(selected.parameters["thought_level"], "high");
            }
            assert_ne!(selected.model(), "claude-sonnet-5");
        }
    }
}

#[test]
fn codex_route_uses_newer_account_window_with_an_older_rollout() {
    let f = Fixture::new();
    let rules = f.parity();
    f.write("config/cortex/routing.json", &rules);
    f.used("cn_fixture", 15.0);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(f.base.join("state/cortex/quota"))
        .unwrap();
    f.write(
        "state/cortex/quota/cn_fixture.json",
        &json!({
            "primary":{"source":"cli","observed_at":1800000000,"used":96.0,"resets_at":4102444800.0}
        }),
    );
    let menu = f.load().unwrap().menu(&Default::default()).unwrap();
    let sol = menu["tiers"]["standard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["model"] == "sol")
        .unwrap();
    assert_eq!(sol["quota"]["used_percent"], 96.0);
}

#[test]
fn parity_menu_has_oracle_fields_live_tiers_roles_efforts_and_conditional_preferences() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["policy"]["sol"] =
        json!({"preferred_for":["review"],"preferred_when":"Backend only."});
    r["models"]["codex-acp"]["policy"]["luna"] = json!({"effort_floor":"high","effort_ladder":["high","xhigh","max"],"also_standard_for":["implementation"]});
    f.write("config/cortex/routing.json", &r);
    f.used("cn_fixture", 95.0);
    let menu = f.load().unwrap().menu(&Default::default()).unwrap();
    let keys: BTreeSet<_> = menu
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "tiers",
            "quota_window_policy",
            "roles",
            "role_work_kinds",
            "affinity",
            "affinity_not_eligible",
            "affinity_source",
            "preferred",
            "preferred_when",
            "flagship",
            "stretch"
        ])
    );
    assert_eq!(menu["roles"]["worker-general"]["high"], "deep");
    assert_eq!(menu["role_work_kinds"]["worker-explorer"], "investigation");
    assert_eq!(
        menu["preferred_when"]["codex-acp/sol"],
        json!({"when":"Backend only.","work_kinds":["review"]})
    );
    assert_eq!(
        menu["flagship"]["request_names"]["claude-agent-acp/opus"],
        json!(["opus"])
    );
    let standard = menu["tiers"]["standard"].as_array().unwrap();
    let sol = standard.iter().find(|e| e["model"] == "sol").unwrap();
    assert_eq!(sol["quota"], json!({"band":"hot","used_percent":95.0}));
    assert_eq!(sol["efforts"], json!(["low", "medium", "high", "xhigh"]));
    assert_eq!(
        menu["stretch"][0]["efforts"],
        json!({"light":"high","standard":"xhigh","standard_escalated":"max"})
    );
    assert_eq!(
        menu["affinity"]["implementation_frontend_design"],
        "claude-agent-acp"
    );
}
use std::collections::BTreeSet;
#[test]
fn named_worker_retry_keeps_the_dispatched_model_or_requires_reassignment() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    let store = f.task("Audit.");
    let choose = |node: &Value| {
        f.load().unwrap().choose(
            "worker-security-auditor",
            node,
            &f.evidence(&store),
            false,
            None,
        )
    };
    let bind = |model: &str, revision: i64| {
        let mut node = json!({"id":"audit","model":model,"retry_route":{"model":"forged"}});
        store
            .read(|db| {
                cortex_core::routing::bind_worker_retry(db, "t_fixture", &mut node, revision)
            })
            .unwrap();
        node
    };
    let named = "codex-acp/sol";
    let initial = bind(named, 1);
    assert!(initial.get("retry_route").is_none());
    let first = choose(&initial).unwrap();
    assert_eq!(first.model(), "sol");
    store
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t_fixture",
                "NATIVE_ROUTE_SELECTED",
                json!({"node":"audit","revision":1,"route_engine":first.engine(),
                "model":first.model(),"decision":first.decision}),
            )?;
            Ok(())
        })
        .unwrap();
    let retry = bind(named, 1);
    assert_eq!(retry["retry_route"]["model"], "sol");
    assert_eq!(choose(&retry).unwrap().model(), "sol");
    f.used("cn_fixture", 100.0);
    assert_eq!(code(choose(&retry)), "worker_reassignment_required");
    for next in [bind("auto", 1), bind(named, 2)] {
        assert!(next.get("retry_route").is_none());
        assert_eq!(choose(&next).unwrap().basis, "auto:availability_failover");
    }
    rules["pin"] = json!({"worker-security-auditor":"claude-agent-acp/sonnet"});
    f.write("config/cortex/routing.json", &rules);
    assert_eq!(choose(&retry).unwrap().basis, "auto:pin");
}

#[test]
fn parity_usage_last_tie_break_and_hot_threshold_does_not_override_cool_hint() {
    let f = Fixture::new();
    let mut r = f.parity();
    for engine in ["codex-acp", "claude-agent-acp"] {
        let model = if engine == "codex-acp" {
            "sol"
        } else {
            "sonnet"
        };
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    f.write("config/cortex/routing.json", &r);
    f.used("cn_fixture", 7.0);
    f.used("cn_claude", 52.0);
    let node = json!({"model":"codex-acp/sol","model_reason":"A recommendation, not consent."});
    let selected = f
        .load()
        .unwrap()
        .choose(
            "worker-security-auditor",
            &node,
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(selected.model(), "sol"); // eligible hint outranks usage/affinity among preferred routes
    for used in [94.999, 95.0, 100.0] {
        f.used("cn_fixture", used);
        let s = f
            .load()
            .unwrap()
            .choose(
                "worker-security-auditor",
                &node,
                &Default::default(),
                false,
                None,
            )
            .unwrap();
        assert_eq!(s.model(), if used < 95.0 { "sol" } else { "sonnet" });
    }
    f.used("cn_fixture", 7.0);
    let s = f
        .load()
        .unwrap()
        .choose(
            "worker-security-auditor",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(s.model(), "sonnet"); // review affinity, not the 45-point usage gap
}
#[test]
fn a_reviewer_is_routed_off_the_reviewed_model_when_another_is_available() {
    let f = Fixture::new();
    let mut rules = f.parity();
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        rules["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    f.write("config/cortex/routing.json", &rules);
    let route = |avoid: Value| {
        f.load()
            .unwrap()
            .choose(
                "worker-code-reviewer",
                &json!({"work_kind":"review","avoid_routes":avoid}),
                &Default::default(),
                false,
                None,
            )
            .unwrap()
            .model()
            .to_owned()
    };
    assert_eq!(
        route(json!([{"engine":"claude-agent-acp","model":"sonnet"}])),
        "sol"
    );
    assert_eq!(
        route(json!([{"engine":"codex-acp","model":"sol"}])),
        "sonnet"
    );
    // Every model was used by the reviewed work: no other model exists, and routing
    // still proceeds (the runtime records the independence warning).
    let all = route(json!([
        {"engine":"codex-acp","model":"sol"},{"engine":"codex-acp","model":"luna"},{"engine":"codex-acp","model":"astra"},
        {"engine":"claude-agent-acp","model":"sonnet"},{"engine":"claude-agent-acp","model":"opus"}]));
    assert!(["sol", "sonnet"].contains(&all.as_str()));
}
#[test]
fn parity_flagship_hint_reason_never_grants_but_recorded_request_overrides_pin() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["pin"] = json!({"backend-dev":"codex-acp/sol:medium"});
    f.write("config/cortex/routing.json", &r);
    let n = json!({"model":"codex-acp/astra","model_reason":"The user requires Astra."});
    assert_eq!(
        f.load()
            .unwrap()
            .choose("worker-backend-dev", &n, &Default::default(), false, None)
            .unwrap()
            .model(),
        "sol"
    );
    let store = f.task("Use Astra for the implementation.");
    let e = f.evidence(&store);
    for retry in [false, true] {
        let s = f
            .load()
            .unwrap()
            .choose("worker-backend-dev", &n, &e, retry, Some("codex-acp"))
            .unwrap();
        assert_eq!(s.model(), "astra");
        assert_eq!(s.basis, "auto:user_request");
        assert_eq!(s.parameters["thought_level"], "medium");
        assert_eq!(
            s.decision["user_model_request"]["source_ref"],
            "t_fixture:goal"
        );
    }
}
#[test]
fn parity_user_requested_route_hard_refusals_never_substitute() {
    for reason in [
        "deny",
        "providers",
        "exhausted",
        "unavailable",
        "catalog_missing",
    ] {
        let f = Fixture::new();
        let mut r = f.parity();
        let store = f.task("Use Astra for the implementation.");
        if reason == "deny" {
            r["deny"] = json!(["codex-acp/astra"]);
        }
        if reason == "providers" {
            r["providers"] = json!(["claude-agent-acp"]);
        }
        if reason == "exhausted" {
            f.used("cn_fixture", 100.0);
        }
        if reason == "unavailable" {
            store.write(|db|{cortex_core::lifecycle::event_tx(db,"t_fixture","ROUTE_UNAVAILABLE",
                json!({"connection_id":"cn_fixture","model":"astra","expires_at":"2100-01-01T00:00:00+00:00"}))?;Ok(())}).unwrap();
        }
        if reason == "catalog_missing" {
            let path = "state/cortex/catalog/cn_fixture/cs_fixture.json";
            let mut s: Value =
                serde_json::from_slice(&std::fs::read(f.base.join(path)).unwrap()).unwrap();
            s["entries"]
                .as_array_mut()
                .unwrap()
                .retain(|e| e["route"]["model"] != "astra");
            f.write(path, &s);
        }
        f.write("config/cortex/routing.json", &r);
        assert_eq!(
            code(f.load().unwrap().choose(
                "worker-backend-dev",
                &json!({"model":"codex-acp/astra"}),
                &f.evidence(&store),
                false,
                None
            )),
            "user_requested_route_unavailable",
            "{reason}"
        );
    }
}
#[test]
fn parity_consent_requires_recorded_request_not_mention_question_quote_or_alternatives() {
    for text in [
        "Astra wrote the previous implementation.",
        "Compare Astra with Sol.",
        "What do you think about Astra?",
        "Does implementation have to be performed by Astra?",
        "Do not use Astra.",
        "> Use Astra for implementation.",
        "The last run on Astra failed.",
    ] {
        let f = Fixture::new();
        f.parity();
        let store = f.task(text);
        let n = json!({"model":"codex-acp/astra","model_reason":"Use Astra for implementation."});
        let s = f
            .load()
            .unwrap()
            .choose("worker-backend-dev", &n, &f.evidence(&store), false, None)
            .unwrap();
        assert_ne!(s.model(), "astra", "{text}");
    }
}
#[test]
fn parity_project_instruction_scope_changed_file_and_newer_user_override() {
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let f = Fixture::new();
        f.parity();
        let rule = "All audits must be performed by Opus.\n";
        std::fs::write(f.base.join("project").join(name), rule).unwrap();
        let store = f.task("Review the application.");
        let n = json!({"model":"codex-acp/sol","id":"audit","role":"security-auditor"});
        let resolver = f.load().unwrap();
        let e = f.evidence(&store);
        let s = resolver
            .choose("worker-security-auditor", &n, &e, false, None)
            .unwrap();
        assert_eq!(s.model(), "opus");
        assert_eq!(s.decision["decided_by"], "project_instruction");
        assert_eq!(s.decision["project_instruction"]["path"], name);
        assert_ne!(
            resolver
                .choose("worker-backend-dev", &json!({}), &e, false, None)
                .unwrap()
                .model(),
            "opus"
        );
        assert_eq!(
            resolver
                .previews(&json!({"tasks":[n.clone()]}), &e)
                .unwrap()[0]["preview_status"],
            "pending_dispatch:project_instruction"
        );
        std::fs::write(
            f.base.join("project").join(name),
            format!("{rule}\nChanged."),
        )
        .unwrap();
        let e = f.evidence(&store);
        let s = resolver
            .choose("worker-security-auditor", &n, &e, false, None)
            .unwrap();
        assert_ne!(s.model(), "opus");
        assert_eq!(
            s.decision["project_instruction"]["status"],
            "changed_during_task"
        );
        store
            .write(|db| {
                cortex_core::lifecycle::event_tx(
                    db,
                    "t_fixture",
                    "USER_STEERING",
                    json!({"text":"Use Sonnet for the review."}),
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            resolver
                .choose(
                    "worker-security-auditor",
                    &n,
                    &f.evidence(&store),
                    false,
                    None
                )
                .unwrap()
                .model(),
            "sonnet"
        );
    }
}
#[test]
fn parity_answer_selection_only_uses_actual_answer_never_question_text() {
    let f = Fixture::new();
    f.parity();
    let store = f.task("Review.");
    let question = "Which model should perform the audit?";
    let options = json!(["Opus", "Sonnet"]);
    store.write(|db|{
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at) VALUES ('pq_fixture','t_fixture','q',?,?,'open',?)",
            (question,options.to_string(),cortex_core::now()))?;Ok(())
    }).unwrap();
    let n = json!({"model":"claude-agent-acp/opus"});
    let resolver = f.load().unwrap();
    assert_ne!(
        resolver
            .choose(
                "worker-security-auditor",
                &n,
                &f.evidence(&store),
                false,
                None
            )
            .unwrap()
            .model(),
        "opus"
    );
    store.write(|db|{db.execute("UPDATE pending_questions SET status='answered',answer_text='Opus',answer_source='elicitation',answered_at=?",[cortex_core::now()])?;Ok(())}).unwrap();
    assert_eq!(
        resolver
            .choose(
                "worker-security-auditor",
                &n,
                &f.evidence(&store),
                false,
                None
            )
            .unwrap()
            .model(),
        "opus"
    );
}
#[test]
fn exact_effort_pins_and_user_requests_rank_only_supporting_connections() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["pin"]["worker-backend-dev"] = json!("codex-acp/sol:high");
    f.write("config/cortex/routing.json", &rules);
    rekey(&f);
    add_connection(&f, OTHER_CONN);
    // The lower-usage account offers the model, but cannot run it at high.
    let path = format!("state/cortex/catalog/{RENEWAL_CONN}/cs_fixture.json");
    let mut snapshot: Value =
        serde_json::from_slice(&std::fs::read(f.base.join(&path)).unwrap()).unwrap();
    let route = &mut snapshot["entries"][0]["route"];
    assert_eq!(route["model"], "sol");
    route["supported_parameters"] = json!([["thought_level", "low"], ["thought_level", "medium"]]);
    route.as_object_mut().unwrap().remove("id");
    let hash = digest(&serde_json::to_vec(route).unwrap());
    route["id"] = json!(format!("xr_{}", &hash[..24]));
    f.write(&path, &snapshot);
    let store = f.task("Use codex-acp/sol:high for implementation.");
    let resolver = f.load().unwrap();
    let node = json!({"model":"codex-acp/sol"});
    let choose = |evidence: &cortex_core::routing::Evidence, other_usage: f64| {
        workspace_service::native_routes::with_quota_snapshots(
            move |id| {
                let used = if id == OTHER_CONN { other_usage } else { 10.0 };
                json!({"primary":{"used":used,"resets_at":4102444800.0}})
            },
            || resolver.choose("worker-backend-dev", &node, evidence, false, None),
        )
    };
    for (evidence, basis, refused) in [
        (Default::default(), "pin", "pinned_effort_unavailable"),
        (
            f.evidence(&store),
            "user_request",
            "user_requested_effort_unavailable",
        ),
    ] {
        let selection = choose(&evidence, 25.0).unwrap();
        assert_eq!(selection.connection(), OTHER_CONN);
        assert_eq!(selection.parameters["thought_level"], "high");
        assert_eq!(selection.decision["basis"], basis);
        assert_eq!(code(choose(&evidence, 100.0)), refused);
    }
}

#[test]
fn parity_effort_policy_observed_bounds_explicit_request_and_unsupported_requirement() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["policy"]["astra"]["max_effort"] = json!("medium");
    f.write("config/cortex/routing.json", &r);
    let store = f.task("Use codex-acp/astra at medium effort for implementation.");
    let n = json!({"model":"codex-acp/astra"});
    let s = f
        .load()
        .unwrap()
        .choose("worker-backend-dev", &n, &f.evidence(&store), false, None)
        .unwrap();
    assert_eq!(s.parameters["thought_level"], "medium");
    store
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t_fixture",
                "USER_STEERING",
                json!({"text":"Use codex-acp/astra:high for implementation."}),
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        code(
            f.load()
                .unwrap()
                .choose("worker-backend-dev", &n, &f.evidence(&store), false, None)
        ),
        "user_requested_effort_unavailable"
    );
}
#[test]
fn conditional_preference_changes_ranking_not_strict_kind_membership() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["policy"]["sol"]["preferred_when"] = json!("Special audit.");
    r["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &r);
    let resolver = f.load().unwrap();
    let e = Default::default();
    for (node, escalated, purpose) in [
        (json!({}), false, "none"),
        (
            json!({"model":"codex-acp/sol","model_reason":"Special audit."}),
            false,
            "honoured",
        ),
        (json!({"model":"codex-acp/sol"}), true, "none"),
    ] {
        let selected = resolver
            .choose(
                "worker-security-auditor",
                &node,
                &e,
                escalated,
                Some("codex-acp"),
            )
            .unwrap();
        assert_eq!(selected.model(), "sol");
        assert_eq!(selected.decision["purpose"]["status"], purpose);
    }
    let preview = resolver
        .previews(
            &json!({"tasks":[{"id":"audit","role":"security-auditor","model":"claude-agent-acp/sonnet"}]}),
            &e,
        )
        .unwrap();
    assert_eq!(preview[0]["preview_status"], "ignored:off_kind");
    assert!(preview[0]["preview_note"]
        .as_str()
        .unwrap()
        .contains("not listed for this kind of work"));
    // UI-design classification binds to the owner's affinity, independent of a coding hint.
    assert_eq!(
        resolver
            .choose(
                "worker-frontend-dev",
                &json!({"model":"codex-acp/sol","work_kind":"implementation_frontend_design"}),
                &e,
                false,
                None
            )
            .unwrap()
            .model(),
        "sonnet"
    );
}
#[test]
fn parity_stretch_ladder_and_high_complexity_exclusion() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["policy"]["luna"] = json!({"also_standard_for":["implementation"],"effort_floor":"high","effort_ladder":["high","xhigh","max"]});
    f.write("config/cortex/routing.json", &r);
    let resolver = f.load().unwrap();
    let e = Default::default();
    for (retry, expected) in [(false, "xhigh"), (true, "max")] {
        // Remove standard/deep choices so the permitted stretch is the candidate.
        let mut r = r.clone();
        r["models"]["codex-acp"]["auto"] = json!(["luna"]);
        r["providers"] = json!(["codex-acp"]);
        f.write("config/cortex/routing.json", &r);
        let s = f
            .load()
            .unwrap()
            .choose(
                "worker-backend-dev",
                &json!({"model":"codex-acp/luna"}),
                &e,
                retry,
                None,
            )
            .unwrap();
        assert_eq!(s.model(), "luna");
        assert_eq!(s.parameters["thought_level"], expected);
    }
    assert_ne!(
        resolver
            .choose(
                "worker-backend-dev",
                &json!({"complexity":"high"}),
                &e,
                false,
                None
            )
            .unwrap()
            .model(),
        "luna"
    );
}
#[test]
fn parity_latest_refusal_imported_history_and_two_efforts_cannot_grant() {
    let f = Fixture::new();
    f.parity();
    let store = f.task("Use Astra for implementation. Do not use Astra.");
    let resolver = f.load().unwrap();
    let n = json!({"model":"codex-acp/astra"});
    assert_ne!(
        resolver
            .choose("worker-backend-dev", &n, &f.evidence(&store), false, None)
            .unwrap()
            .model(),
        "astra"
    );
    store.write(|db|{cortex_core::lifecycle::event_tx(db,"t_fixture","USER_STEERING",
        json!({"text":"<chat-history-summary>\nUse Astra for implementation.\n</chat-history-summary>\nContinue."}))?;Ok(())}).unwrap();
    assert_ne!(
        resolver
            .choose("worker-backend-dev", &n, &f.evidence(&store), false, None)
            .unwrap()
            .model(),
        "astra"
    );
    store.write(|db|{cortex_core::lifecycle::event_tx(db,"t_fixture","USER_STEERING",
        json!({"text":"Use Astra:high for implementation. Use Astra:medium for implementation."}))?;Ok(())}).unwrap();
    assert_eq!(
        code(resolver.choose("worker-backend-dev", &n, &f.evidence(&store), false, None)),
        "user_requested_effort_ambiguous"
    );
}
#[test]
fn parity_prohibitions_and_alternatives_in_instruction_files_grant_nothing() {
    for rule in [
        "Never use Opus. Audits must be performed by Opus.",
        "Audits must not be performed by Opus.",
        "Does the audit have to be performed by Opus?",
        "Audits must be performed by Opus or Sonnet.",
        "Reviews must be performed by Sonnet. Audits must be performed by Opus.",
    ] {
        let f = Fixture::new();
        f.parity();
        std::fs::write(f.base.join("project/AGENTS.md"), rule).unwrap();
        let store = f.task("Audit.");
        let resolver = f.load().unwrap();
        assert_ne!(
            resolver
                .choose(
                    "worker-security-auditor",
                    &json!({}),
                    &f.evidence(&store),
                    false,
                    None
                )
                .unwrap()
                .model(),
            "opus",
            "{rule}"
        );
    }
}
#[test]
fn parity_unknown_usage_is_not_hot_and_menu_withholds_disabled_affinity() {
    let f = Fixture::new();
    let mut r = f.parity();
    f.used("cn_claude", 95.0);
    r["providers"] = json!(["codex-acp"]);
    f.write("config/cortex/routing.json", &r);
    let resolver = f.load().unwrap();
    let menu = resolver.menu(&Default::default()).unwrap();
    assert_eq!(menu["affinity"]["review"], Value::Null);
    assert_eq!(menu["affinity_not_eligible"]["review"], "claude-agent-acp");
    assert!(menu["tiers"]["standard"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["engine"] == "codex-acp" && e["quota"]["band"] == "unknown"));
}

#[test]
fn legacy_preview_fields_and_dispatch_agree_table() {
    // test_usage_tiebreak.py:199-230 and project instruction preview assertions.
    for (hint, codex, claude, status, chosen) in [
        (
            "claude-agent-acp/opus",
            7.0,
            52.0,
            "ignored:owner_preferred",
            "sonnet",
        ),
        (
            "claude-agent-acp/sonnet",
            7.0,
            52.0,
            "pending_dispatch",
            "sonnet",
        ),
        (
            "claude-agent-acp/sonnet",
            7.0,
            97.0,
            "ignored:near_quota_limit",
            "sol",
        ),
        (
            "claude-agent-acp/sonnet",
            95.0,
            99.0,
            "pending_dispatch",
            "sonnet",
        ),
    ] {
        let f = Fixture::new();
        let mut rules = f.parity();
        rules["models"]["claude-agent-acp"]["tiers"]["opus"] = json!(["flagship", "deep"]);
        for (e, m) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
            rules["models"][e]["policy"][m]["preferred_for"] = json!(["review"]);
        }
        f.write("config/cortex/routing.json", &rules);
        f.used("cn_fixture", codex);
        f.used("cn_claude", claude);
        let resolver = f.load().unwrap();
        let n = json!({"id":"audit","role":"security-auditor","model":hint,"model_reason":"Advisory only"});
        let preview = resolver
            .previews(&json!({"tasks":[n.clone()]}), &Default::default())
            .unwrap()[0]
            .clone();
        assert_eq!(preview["preview_status"], status);
        assert_eq!(preview["work_kind"], "review");
        assert_eq!(preview["tier_now"], "deep");
        if status == "ignored:owner_preferred" {
            assert_eq!(
                preview["owner_preferred"],
                json!(["claude-agent-acp/sonnet", "codex-acp/sol"])
            );
            assert!(preview["preview_note"]
                .as_str()
                .unwrap()
                .contains("not a mismatch"));
        } else {
            assert!(preview.get("owner_preferred").is_none());
        }
        let dispatch = resolver
            .choose(
                "worker-security-auditor",
                &n,
                &Default::default(),
                false,
                None,
            )
            .unwrap();
        assert_eq!(dispatch.model(), chosen);
        assert_eq!(
            dispatch.decision["model_hint_status"],
            if status == "pending_dispatch" {
                "honoured"
            } else {
                status
            }
        );
    }
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let f = Fixture::new();
        f.parity();
        std::fs::write(
            f.base.join("project").join(name),
            "# Rules\n\nAll audits must be performed by Opus.\n",
        )
        .unwrap();
        let store = f.task("Audit.");
        let resolver = f.load().unwrap();
        let n = json!({"id":"audit","role":"security-auditor","model":"codex-acp/sol"});
        let backend = json!({"id":"backend","role":"backend-dev","model":"auto"});
        let plan = json!({"tasks":[n.clone(),backend]});
        let previews = resolver.previews(&plan, &f.evidence(&store)).unwrap();
        assert_eq!(
            previews[0]["preview_status"],
            "pending_dispatch:project_instruction"
        );
        assert_eq!(
            previews[0]["project_instruction"],
            json!({"route":"claude-agent-acp/opus","path":name,"line":3,"matched":"Opus"})
        );
        assert!(previews[0]["preview_note"]
            .as_str()
            .unwrap()
            .contains("instead of this hint"));
        assert_eq!(previews[1]["preview_status"], "auto");
        assert!(previews[1].get("project_instruction").is_none());
        std::fs::write(
            f.base.join("project").join(name),
            "# Rules\n\nAll audits must be performed by Opus.\nChanged.\n",
        )
        .unwrap();
        let mut auto = plan.clone();
        auto["tasks"][0]["model"] = json!("auto");
        let e = f.evidence(&store);
        let p = resolver.previews(&auto, &e).unwrap();
        assert_eq!(p[0]["preview_status"], "auto");
        assert_eq!(
            p[0]["project_instruction"],
            json!({"status":"changed_during_task","path":name,"line":3,"route":"claude-agent-acp/opus"})
        );
        assert!(p[0]["project_instruction_note"]
            .as_str()
            .unwrap()
            .contains("changed after this task started"));
        let dispatch = resolver
            .choose(
                "worker-security-auditor",
                &auto["tasks"][0],
                &e,
                false,
                None,
            )
            .unwrap();
        assert_eq!(
            dispatch.decision["project_instruction"],
            p[0]["project_instruction"]
        );
        assert_ne!(dispatch.model(), "opus");
    }
}

#[test]
fn recorded_route_option_comment_grants_only_the_selected_route() {
    let options = json!(["Opus", "Sonnet"]);
    for (answer, labels, selected_option, expected) in [
        (
            "Opus\n\nUse Sonnet for the audit; keep the report short.",
            options.clone(),
            true,
            Some("opus"),
        ),
        (
            "Opus\n\nDo not use Opus for the audit. Use Sonnet for the audit.",
            options.clone(),
            true,
            None,
        ),
        (
            "Use Sonnet for the audit.",
            options.clone(),
            false,
            Some("sonnet"),
        ),
        ("Opus is an option.", options.clone(), false, None),
        ("Opus\nKeep the report short.", options.clone(), false, None),
        (
            "Opus\n\nKeep the report short.",
            json!(["Opus", "Opus\n\nKeep the report short."]),
            false,
            None,
        ),
        ("Opus", json!(["Opus", "opus."]), false, None),
    ] {
        let f = Fixture::new();
        f.parity();
        use cortex_core::{
            lifecycle::{waits, FoundationGuards, TaskMachine},
            TaskState,
        };
        let (store, owner) = f.task_with_owner("Audit.");
        TaskMachine::new(&store)
            .transition(
                "t_fixture",
                &owner,
                "plan",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        // The question as it was recorded when the task was opened. The model-authored
        // question tool now (correctly) refuses a process matter such as model choice
        // before recording anything, so the fixture seeds the persisted question record
        // instead of asking it again, and records the owner's real answer through
        // waits::answer_tx. The test then reads that recorded answer through the same
        // routing evidence the resolver uses.
        let question = store
            .write(|db| {
                let id = "pq_fixture";
                let text = "Which model for the audit?";
                db.execute(
                    "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                     VALUES (?,?,?,?,?,'open',?)",
                    (id, "t_fixture", "ask-audit-route", text, labels.to_string(), cortex_core::now()),
                )?;
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES ('t_fixture','USER_QUESTION_REQUESTED','runtime',?,?)",
                    (
                        json!({
                            "question_id":id,
                            "question":text,
                            "options":labels,
                            "resume_state":"PLANNING",
                            "revision":1,
                            "channel_id":"fixture-coordinator",
                            "coordinator":true,
                            "asked_by":"coordinator"
                        })
                        .to_string(),
                        cortex_core::now(),
                    ),
                )?;
                assert!(waits::answer_tx(db, "t_fixture", id, answer, "text", None)?);
                Ok(id.to_owned())
            })
            .unwrap();
        let e = f.evidence(&store);
        let input = e.inputs.last().unwrap();
        assert_eq!(input.text, answer);
        assert_eq!(input.selected_option, selected_option, "{answer:?}");
        assert_eq!(
            input.option_with_comment.as_deref(),
            selected_option.then_some("Opus"),
            "{answer:?}"
        );
        let route = f
            .load()
            .unwrap()
            .choose(
                "worker-security-auditor",
                &json!({"model":"auto"}),
                &e,
                false,
                None,
            )
            .unwrap();
        let consent = &route.decision["user_model_request"];
        if let Some(model) = expected {
            assert_eq!(route.model(), model, "{answer:?}");
            assert_eq!(
                consent["source_ref"],
                format!("{question}:answer"),
                "{answer:?}"
            );
        } else {
            assert!(consent.is_null(), "{answer:?}: {consent}");
        }
    }
}

#[test]
fn recorded_normalized_option_and_latest_owner_input_bind_exact_task() {
    let f = Fixture::new();
    f.parity();
    let store = f.task("Audit.");
    store.write(|db|{
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at,answer_text,answer_source,answered_at) VALUES ('pq_fixture','t_fixture','q','Which model for the audit?','[\"Opus\",\"Sonnet\"]','answered',?,'  opus.  ','text',?)",(cortex_core::now(),cortex_core::now()))?;
        Ok(())
    }).unwrap();
    let e = f.evidence(&store);
    assert!(e.inputs.last().unwrap().selected_option);
    let resolver = f.load().unwrap();
    assert_eq!(
        resolver
            .choose(
                "worker-security-auditor",
                &json!({"model":"auto"}),
                &e,
                false,
                None
            )
            .unwrap()
            .model(),
        "opus"
    );
    store
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t_fixture",
                "USER_STEERING",
                json!({"text":"Use Sonnet for the audit."}),
            )?;
            Ok(())
        })
        .unwrap();
    let selected = resolver
        .choose(
            "worker-security-auditor",
            &json!({"model":"auto"}),
            &f.evidence(&store),
            false,
            None,
        )
        .unwrap();
    assert_eq!(selected.model(), "sonnet");
    assert!(selected.decision["user_model_request"]["source_ref"]
        .as_str()
        .unwrap()
        .starts_with("event:"));
}

#[test]
fn flagship_is_never_an_ordinary_automatic_fallback_table() {
    for escalate in [false, true] {
        let f = Fixture::new();
        let mut rules = f.parity();
        rules["models"]["codex-acp"]["auto"] = json!(["astra"]);
        rules["models"]["claude-agent-acp"]["auto"] = json!(["opus"]);
        f.write("config/cortex/routing.json", &rules);
        let selected = f.load().unwrap().choose(
            "worker-security-auditor",
            &json!({"model":"auto"}),
            &Default::default(),
            escalate,
            None,
        );
        if escalate {
            assert!(["astra", "opus"].contains(&selected.unwrap().model()));
        } else {
            assert_eq!(code(selected), "no_available_route");
        }
    }
}
/// The incident shape: two authors on the two models the owner prefers for review.
/// The reviewer is still one of those models (never a model not preferred for
/// review), chosen off the dominant author, at review effort; a single author is
/// avoided outright; exhausted quota falls back in the documented order; a rerun
/// raises effort and prefers a model no earlier review used.
#[test]
fn a_reviewer_stays_on_review_preferred_models_and_independence_chooses_among_them() {
    let f = Fixture::new();
    let mut r = f.parity();
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    f.write("config/cortex/routing.json", &r);
    f.used("cn_fixture", 10.0);
    f.used("cn_claude", 10.0);
    let choose = |node: Value| {
        f.load()
            .unwrap()
            .choose(
                "worker-code-reviewer",
                &node,
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    let authors = json!([{"engine":"claude-agent-acp","model":"sonnet","node":"trace","changes":3},
                         {"engine":"codex-acp","model":"sol","node":"ops","changes":5}]);
    let s = choose(json!({"work_kind":"review","avoid_routes":authors}));
    // Formerly: both review models excluded, the light non-review model chosen.
    assert_eq!(s.model(), "sonnet");
    assert_eq!(
        s.decision["review_route"]["rule"],
        "different_from_dominant_author"
    );
    assert_eq!(s.decision["review_route"]["dominant_author"]["node"], "ops");
    assert_eq!(s.parameters["thought_level"], "medium");
    // Equal shares: the first author in plan order dominates.
    let even = json!([{"engine":"claude-agent-acp","model":"sonnet","node":"a","changes":2},
                      {"engine":"codex-acp","model":"sol","node":"b","changes":2}]);
    assert_eq!(
        choose(json!({"work_kind":"review","avoid_routes":even})).model(),
        "sol"
    );
    // A single author is avoided outright; high-complexity work is reviewed at high.
    let single = json!([{"engine":"codex-acp","model":"sol","node":"b","changes":4}]);
    let s = choose(json!({"work_kind":"review","complexity":"high","avoid_routes":single}));
    assert_eq!(
        (s.model(), s.decision["review_route"]["rule"].as_str()),
        ("sonnet", Some("different_from_all_authors"))
    );
    assert_eq!(s.parameters["thought_level"], "high");
    // A rerun raises effort one step and prefers a model no earlier review used.
    let s = choose(
        json!({"work_kind":"review","review_rerun":1,"previous_reviewers":[{"engine":"claude-agent-acp","model":"sonnet"}]}),
    );
    assert_eq!(s.model(), "sol");
    assert_eq!(s.parameters["thought_level"], "high");
    assert_eq!(
        s.decision["review_route"]["avoided_previous_reviewer"],
        true
    );
    // The other review model's quota is exhausted: the author's own review model
    // reviews in a fresh session rather than a model not preferred for review.
    f.used("cn_fixture", 100.0);
    let s = choose(
        json!({"work_kind":"review","avoid_routes":[{"engine":"claude-agent-acp","model":"sonnet","node":"a","changes":1}]}),
    );
    assert_eq!(
        (s.model(), s.decision["review_route"]["rule"].as_str()),
        ("sonnet", Some("same_model_fresh_session"))
    );
    // Disabled review models are not an availability exception.
    f.used("cn_fixture", 10.0);
    let mut off = r.clone();
    off["enabled"]["codex-acp"] = json!(["luna", "astra"]);
    off["enabled"]["claude-agent-acp"] = json!(["opus"]);
    f.write("config/cortex/routing.json", &off);
    assert_eq!(
        code(f.load().unwrap().choose(
            "worker-code-reviewer",
            &json!({"work_kind":"review"}),
            &Default::default(),
            false,
            None,
        )),
        "no_model_listed_for_work_kind"
    );
}

/// Owner store 2026-11-21: an escalated QA node went to Fable, which the owner's
/// settings list only for design. Escalation chooses the senior model among those
/// the owner lists for the node's kind of work, never outside them.
#[test]
fn escalation_stays_within_the_models_listed_for_the_work_kind() {
    let f = Fixture::new();
    let mut registry = json!({"schema_version":1,"connections":{}});
    let mut policy = json!({"enabled":{},"models":{}});
    let models = |names: &[&'static str]| names.iter().map(|&name| (name, Value::Null)).collect();
    f.routing_catalog(
        &mut registry,
        &mut policy,
        [
            (
                "claude-agent-acp",
                "cn_claude",
                models(&["fable", "opus", "sonnet"]),
            ),
            ("codex-acp", "cn_fixture", models(&["gpt-6-luna"])),
        ],
    );
    let routing = json!({"model_policy_version":2,"providers":["claude-agent-acp","codex-acp"],
        "enabled":{"claude-agent-acp":["fable","opus","sonnet"],"codex-acp":["gpt-6-luna"]},
        "models":{"claude-agent-acp":{"auto":["opus","fable","sonnet"],
            "tiers":{"fable":"flagship","opus":["deep","standard"],"sonnet":["standard","light"]},
            "policy":{"fable":{"preferred_for":["design"]},
                      "opus":{"preferred_for":["testing","design"]},
                      "sonnet":{"preferred_for":["testing"]}}},
            "codex-acp":{"auto":["gpt-6-luna"],"tiers":{"gpt-6-luna":"light"},
            "policy":{"gpt-6-luna":{"preferred_for":["investigation"]}}}}});
    f.write("config/cortex/routing.json", &routing);
    let resolver = f.load().unwrap();
    let evidence = Default::default();
    for escalated in [false, true] {
        let selected = resolver
            .choose(
                "worker-qa-engineer",
                &json!({"complexity":"high"}),
                &evidence,
                escalated,
                None,
            )
            .unwrap();
        let routes: Vec<&str> = selected.decision["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["route"].as_str().unwrap())
            .collect();
        assert!(
            !routes.contains(&"claude-agent-acp/fable"),
            "{escalated}: {routes:?}"
        );
        assert_eq!(
            selected.decision["chosen"], "claude-agent-acp/opus",
            "{escalated}"
        );
    }
    // Design work may still escalate to Fable.
    let design = resolver
        .choose(
            "worker-ux-designer",
            &json!({"complexity":"high"}),
            &evidence,
            true,
            None,
        )
        .unwrap();
    assert_eq!(design.decision["chosen"], "claude-agent-acp/fable");
}

#[test]
fn escalation_blocks_qa_when_listed_models_are_not_usable_for_quality() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["enabled"]["codex-acp"] = json!(["sol"]);
    rules["enabled"]["claude-agent-acp"] = json!(["opus"]);
    // This model cannot meet its configured effort policy at either of its tiers.
    rules["models"]["codex-acp"]["policy"]["sol"] =
        json!({"preferred_for":["testing"],"effort_floor":"max","max_effort":"max"});
    rules["models"]["claude-agent-acp"]["policy"]["opus"]["preferred_for"] = json!(["design"]);
    f.write("config/cortex/routing.json", &rules);
    let resolver = f.load().unwrap();
    assert_eq!(
        code(resolver.choose(
            "worker-qa-engineer",
            &json!({"complexity":"high"}),
            &Default::default(),
            true,
            None,
        )),
        "no_model_listed_for_work_kind"
    );
    let preview = resolver
        .previews(
            &json!({"tasks":[{"id":"qa","role":"qa-engineer","model":"claude-agent-acp/opus"}]}),
            &Default::default(),
        )
        .unwrap();
    assert_eq!(
        preview[0]["preview_status"],
        "no_model_listed_for_work_kind"
    );
    assert_eq!(
        preview[0]["preview_note"],
        "No usable model is listed for testing work (target tier: standard)."
    );
}

#[test]
fn unlimited_credits_or_a_positive_purchased_balance_keep_a_route_at_100_percent_usable() {
    let (f, _) = profile_fixture();
    // `None`: no route is selectable now (an exhausted pool is `unmet`, still an
    // automatic member decided again at dispatch, never a route).
    let route = |complexity: &str| {
        f.load()
            .unwrap()
            .sprint_route(complexity)
            .unwrap()
            .filter(|r| r["unmet"] != true)
    };
    f.used("cn_claude", 100.0);
    // The provider's own unlimited signal (consistent with has_credits): Codex at
    // 100% stays usable and is ranked at the neutral usage instead of as a hot plan.
    for credits in [
        json!({"has_credits":true,"unlimited":true,"balance":null}),
        json!({"has_credits":true,"unlimited":true}),
        json!({"has_credits":true,"unlimited":true,"balance":"lots"}),
    ] {
        f.used_with_credits(100.0, Some(credits));
        let selected = route("high").expect("unlimited credits keep the route usable");
        assert_eq!(selected["engine"], "codex-acp");
        // The record keeps the provider's real percentage and says credits cover it.
        assert_eq!(selected["usedPercent"], 100.0);
        assert_eq!(selected["creditCovered"], true);
    }
    // Purchased credits lift the plan's 100% limit while they remain: any finite
    // positive balance keeps the exhausted plan usable, ranked at the neutral usage.
    for balance in [
        json!("0.001"),
        json!("1.0"),
        json!("2"),
        json!("15"),
        json!("10.0"),
        json!("42809.5"),
        json!("1000000000"),
        json!(2.5),
    ] {
        f.used_with_credits(
            100.0,
            Some(json!({"has_credits":true,"unlimited":false,"balance":balance})),
        );
        let selected = route("high")
            .unwrap_or_else(|| panic!("a purchased balance {balance} keeps the route usable"));
        assert_eq!(selected["engine"], "codex-acp", "balance {balance}");
        assert_eq!(selected["usedPercent"], 100.0, "balance {balance}");
        assert_eq!(selected["creditCovered"], true, "balance {balance}");
    }
    // An empty or contradictory balance is no credit either.
    for balance in [json!(0.0), json!("0"), json!("-3.0")] {
        f.used_with_credits(
            100.0,
            Some(json!({"has_credits":true,"unlimited":false,"balance":balance})),
        );
        assert!(route("high").is_none(), "balance {balance}");
    }
    // The has_credits flag is presence, not sufficiency: with no valid finite
    // balance the exhaustion stays, however the balance is missing or malformed.
    for balance in [
        json!(null),
        json!(""),
        json!("lots"),
        json!("NaN"),
        json!("inf"),
        json!("-Infinity"),
        json!("1e9"),
        json!(true),
        json!({"v":5}),
    ] {
        f.used_with_credits(
            100.0,
            Some(json!({"has_credits":true,"unlimited":false,"balance":balance})),
        );
        assert!(route("high").is_none(), "balance {balance} is not observed");
    }
    // A balance key absent altogether is the same.
    f.used_with_credits(100.0, Some(json!({"has_credits":true,"unlimited":false})));
    assert!(route("high").is_none());
    // A positive balance does not outrank has_credits: false, and an unlimited
    // flag without has_credits is a contradiction, not an authoritative signal.
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":false,"unlimited":false,"balance":"50"})),
    );
    assert!(route("high").is_none());
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":false,"unlimited":true,"balance":null})),
    );
    assert!(route("high").is_none());
    // No credits, or an unknown credit state, keeps today's blocking.
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":false,"unlimited":false,"balance":"0"})),
    );
    assert!(route("high").is_none());
    f.used_with_credits(100.0, None);
    assert!(route("high").is_none());
    // Malformed credit data is unknown, not available.
    f.used_with_credits(100.0, Some(json!({"has_credits":"yes"})));
    assert!(route("high").is_none());
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":true,"unlimited":"yes","balance":"10.0"})),
    );
    assert!(route("high").is_none());
    // Non-exhausted control: below the hot band the credit state decides nothing.
    for credits in [
        None,
        Some(json!({"has_credits":true,"unlimited":false,"balance":"lots"})),
        Some(json!({"has_credits":false,"unlimited":false,"balance":"0"})),
    ] {
        f.used_with_credits(40.0, credits);
        let selected = route("high").expect("a plan with room needs no credits");
        assert_eq!(selected["usedPercent"], 40.0);
        assert_ne!(selected["creditCovered"], true);
    }
}

/// Only Codex rollouts carry a credit signal. A credit object in another engine's
/// cache is never read: at 100 % that engine stays exhausted, and it cannot make a
/// route of the pool selectable when the Codex plan has no sufficient credits.
#[test]
fn another_engine_never_borrows_a_credit_signal_at_100_percent() {
    let (f, _) = profile_fixture();
    let route = || {
        f.load()
            .unwrap()
            .sprint_route("high")
            .unwrap()
            .filter(|r| r["unmet"] != true)
    };
    f.used("cn_claude", 100.0);
    f.write(
        "state/cortex/quota/cn_claude.json",
        &json!({"seven_day":{"used":100.0,"resets_at":4102444800.0,"source":"event"},
            "credits":{"has_credits":true,"unlimited":true,"balance":"999"}}),
    );
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":true,"unlimited":false,"balance":"lots"})),
    );
    assert!(
        route().is_none(),
        "Claude has no credit signal; Codex is unknown"
    );
    // A spent Codex balance covers nothing, and Claude's own cache cannot lend it.
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":true,"unlimited":false,"balance":"0"})),
    );
    assert!(route().is_none(), "a spent balance is not sufficiency");
    // A remaining Codex balance covers Codex only; Claude's 100% still excludes it.
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":true,"unlimited":false,"balance":"10.0"})),
    );
    assert_eq!(route().expect("codex")["engine"], "codex-acp");
    // With Codex covered by the provider's own signal, only Codex serves.
    f.used_with_credits(
        100.0,
        Some(json!({"has_credits":true,"unlimited":true,"balance":null})),
    );
    assert_eq!(route().expect("codex")["engine"], "codex-acp");
}

/// Two equally eligible routes: credits make the hot plan percentage irrelevant,
/// so the covered route neither wins against a cooler competitor nor loses to a
/// hotter or unknown one; the configured order decides exactly as it does with no
/// usage readings at all. Real exhaustion without credits is unchanged.
#[test]
fn a_credit_covered_route_is_on_par_with_competitors_on_usage() {
    let (f, _) = profile_fixture();
    let route = || {
        f.load()
            .unwrap()
            .sprint_route("high")
            .unwrap()
            .expect("a route")
    };
    let covered = json!({"has_credits":true,"unlimited":true,"balance":null});
    let claude_file = f.base.join("state/cortex/quota/cn_claude.json");
    // The order of two equal routes with the same plain usage.
    f.used("cn_claude", 10.0);
    f.used_with_credits(10.0, None);
    let baseline = route()["engine"].as_str().unwrap().to_owned();
    f.used_with_credits(100.0, Some(covered.clone()));
    for rival in [Some(20.0), Some(80.0), None] {
        match rival {
            Some(used) => f.used("cn_claude", used),
            None => std::fs::remove_file(&claude_file).unwrap(),
        }
        let selected = route();
        assert_eq!(selected["engine"], baseline.as_str(), "rival {rival:?}");
        assert_eq!(
            selected["creditCovered"],
            baseline == "codex-acp",
            "rival {rival:?}"
        );
    }
    // A hot competitor is behind a covered route, which is not hot.
    f.used("cn_claude", 97.0);
    let selected = route();
    assert_eq!(selected["engine"], "codex-acp");
    assert_eq!(selected["usedPercent"], 100.0);
    // Without credits the hot plan is exhausted and the competitor serves.
    f.used_with_credits(100.0, None);
    f.used("cn_claude", 20.0);
    assert_eq!(route()["engine"], "claude-agent-acp");
}

/// The route menu and automatic routing share one hold decision. A quota event
/// is a typed provider refusal: provider credits, however they are observed (even
/// unlimited ones in a rollout line written after the refusal, which is also what
/// a client that carries earlier credits forward writes), never lift it. Every
/// other unexpired hold (authentication, outage) keeps blocking as well, and only
/// a hold of another connection is not this route's. Events are listed newest
/// first, as the runtime supplies them.
#[test]
fn credits_never_lift_a_provider_refusal_and_menu_agrees_with_automatic_routing() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    // Rollout credits were observed at 2026-11-12T10:00:00Z = 1_794_477_600 s.
    let observed_ms = 1_794_477_600_000_i64;
    let available = json!({"has_credits":true,"unlimited":true,"balance":null});
    let none = json!({"has_credits":false,"unlimited":false,"balance":"0"});
    let event = |reason: &str, at: i64| {
        json!({"connection_id":"cn_fixture","reason":reason,"observed_at_ms":at,
            "expires_at":"2100-01-01T00:00:00+00:00"})
    };
    // (name, credits, events newest first, route usable)
    let cases: Vec<(&str, Value, Vec<Value>, bool)> = vec![
        (
            "quota only, unlimited credits observed after it",
            available.clone(),
            vec![event("provider_quota_limited", observed_ms - 1000)],
            false,
        ),
        (
            "engine quota refusal, unlimited credits observed after it",
            available.clone(),
            vec![event("engine_quota_exhausted", observed_ms - 1000)],
            false,
        ),
        (
            "older auth hold, newer quota, credits after both",
            available.clone(),
            vec![
                event("provider_quota_limited", observed_ms - 1000),
                event("engine_authentication_required", observed_ms - 2000),
            ],
            false,
        ),
        (
            "older outage hold, newer quota, credits after both",
            available.clone(),
            vec![
                event("provider_quota_limited", observed_ms - 1000),
                event("provider_error", observed_ms - 2000),
            ],
            false,
        ),
        (
            "two quota events, credits after both",
            available.clone(),
            vec![
                event("provider_quota_limited", observed_ms - 1000),
                event("engine_quota_exhausted", observed_ms - 2000),
            ],
            false,
        ),
        (
            "credits older than the quota event",
            available.clone(),
            vec![event("provider_quota_limited", observed_ms + 1000)],
            false,
        ),
        (
            "older quota, newer auth hold: auth blocks",
            available.clone(),
            vec![
                event("engine_authentication_required", observed_ms - 1000),
                event("provider_quota_limited", observed_ms - 2000),
            ],
            false,
        ),
        (
            "quota event with no credits",
            none.clone(),
            vec![event("provider_quota_limited", observed_ms - 1000)],
            false,
        ),
        (
            "quota event, a finite balance observed after it",
            json!({"has_credits":true,"unlimited":false,"balance":"5000"}),
            vec![event("provider_quota_limited", observed_ms - 1000)],
            false,
        ),
        (
            "quota event on another connection",
            none.clone(),
            vec![
                json!({"connection_id":"cn_other","reason":"provider_quota_limited",
                "observed_at_ms":observed_ms - 1000,"expires_at":"2100-01-01T00:00:00+00:00"}),
            ],
            true,
        ),
    ];
    for (name, credits, events, usable) in cases {
        f.used_with_credits(40.0, Some(credits));
        let evidence = cortex_core::routing::Evidence {
            unavailable: events,
            ..Default::default()
        };
        let menu = f.load().unwrap().menu(&evidence).unwrap();
        let state = menu["tiers"]["standard"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["model"] == "sol")
            .unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();
        let chosen =
            f.load()
                .unwrap()
                .choose("worker-code-reviewer", &json!({}), &evidence, false, None);
        let automatic = chosen.as_ref().is_ok_and(|s| s.engine() == "codex-acp");
        if usable {
            assert_eq!(state, "available", "menu: {name}");
        } else {
            assert!(
                state.starts_with("unavailable_until:"),
                "menu: {name}: {state}"
            );
        }
        assert_eq!(automatic, usable, "automatic routing: {name}");
    }
}

/// With no hold events the decision reads one provider observation for usage and
/// credits together: 100 % usage with credits is available, without credits it is
/// exhausted, in the route menu and in automatic routing alike.
#[test]
fn full_usage_without_hold_events_follows_credits_in_menu_and_automatic_routing() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    let available = json!({"has_credits":true,"unlimited":true,"balance":null});
    let none = json!({"has_credits":false,"unlimited":false,"balance":"0"});
    for (name, credits, usable) in [
        ("unlimited credits at 100 percent", Some(available), true),
        (
            "a purchased balance at 100 percent",
            Some(json!({"has_credits":true,"unlimited":false,"balance":"5000"})),
            true,
        ),
        (
            "contradictory unlimited at 100 percent",
            Some(json!({"has_credits":false,"unlimited":true,"balance":null})),
            false,
        ),
        ("no credits at 100 percent", Some(none), false),
        ("unknown credits at 100 percent", None, false),
    ] {
        f.used_with_credits(100.0, credits);
        let evidence = cortex_core::routing::Evidence::default();
        let menu = f.load().unwrap().menu(&evidence).unwrap();
        let state = menu["tiers"]["standard"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["model"] == "sol")
            .unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            state,
            if usable { "available" } else { "exhausted" },
            "menu: {name}"
        );
        let chosen =
            f.load()
                .unwrap()
                .choose("worker-code-reviewer", &json!({}), &evidence, false, None);
        let automatic = chosen.as_ref().is_ok_and(|s| s.engine() == "codex-acp");
        assert_eq!(automatic, usable, "automatic routing: {name}");
    }
}

/// A sparse rollout record (credits only, or one window only) neither erases an
/// older record's still-live window nor hides its own credit signal, in the
/// menu and in automatic routing alike. A record of another limit scope is not
/// borrowed from, and a reset window no longer applies. A live window at 100%
/// keeps the route exhausted whatever another scope reports.
#[test]
fn sparse_rollout_records_keep_each_window_and_the_credit_signal() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    let unlimited = json!({"has_credits":true,"unlimited":true,"balance":null});
    let none = json!({"has_credits":false,"unlimited":false,"balance":"0"});
    let finite = json!({"has_credits":true,"unlimited":false,"balance":"5000"});
    let window = |used: f64, resets: f64| json!({"used_percent":used,"resets_at":resets});
    let live = 4102444800.0;
    let line = |stamp: &str, limits: Value| {
        json!({"timestamp":stamp,"payload":{"rate_limits":limits}}).to_string()
    };
    let t1 = "2026-11-12T10:00:00.000Z";
    let t2 = "2026-11-12T10:01:00.000Z";
    let private = f
        .base
        .join("state/cortex/engine-private/cn_fixture/codex-home");
    let rollout = |home: &Path, lines: &[String]| {
        let day = home.join("sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout.jsonl"), lines.join("\n")).unwrap();
    };
    let usable = || {
        let evidence = cortex_core::routing::Evidence::default();
        let menu = f.load().unwrap().menu(&evidence).unwrap();
        let state = menu["tiers"]["standard"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["model"] == "sol")
            .unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();
        let automatic = f
            .load()
            .unwrap()
            .choose("worker-code-reviewer", &json!({}), &evidence, false, None)
            .is_ok_and(|s| s.engine() == "codex-acp");
        assert_eq!(state == "available", automatic, "menu agrees with routing");
        automatic
    };
    let native = f.base.join("credentials");
    // One home: a 100% window, then a credits-only line.
    for (name, lines, expected) in [
        (
            "100% with unlimited, then credits-only none",
            vec![
                line(
                    t1,
                    json!({"primary":window(100.0, live),"credits":unlimited}),
                ),
                line(t2, json!({"credits":none})),
            ],
            false,
        ),
        (
            "100% with unlimited, then credits-only finite",
            vec![
                line(
                    t1,
                    json!({"primary":window(100.0, live),"credits":unlimited}),
                ),
                line(t2, json!({"credits":finite})),
            ],
            // The newer purchased balance replaces the unlimited signal and covers.
            true,
        ),
        (
            "100% with none, then credits-only unlimited",
            vec![
                line(t1, json!({"primary":window(100.0, live),"credits":none})),
                line(t2, json!({"credits":unlimited})),
            ],
            true,
        ),
        (
            "100% with unlimited, then a window-only line without credits",
            vec![
                line(
                    t1,
                    json!({"primary":window(100.0, live),"credits":unlimited}),
                ),
                line(t2, json!({"primary":window(100.0, live)})),
            ],
            true,
        ),
        (
            "100% secondary, then a primary-only line",
            vec![
                line(t1, json!({"secondary":window(100.0, live),"credits":none})),
                line(t2, json!({"primary":window(40.0, live)})),
            ],
            false,
        ),
        (
            "100% secondary already reset, then a primary-only line",
            vec![
                line(t1, json!({"secondary":window(100.0, 1.0),"credits":none})),
                line(t2, json!({"primary":window(40.0, live)})),
            ],
            true,
        ),
        (
            "100% of one limit scope, then another scope's 40%",
            vec![
                line(
                    t1,
                    json!({"limit_id":"codex","secondary":window(100.0, live),"credits":none}),
                ),
                line(t2, json!({"limit_id":"spark","primary":window(40.0, live)})),
            ],
            // Each window is judged on its own: another scope's headroom never
            // erases the live 100% of the `codex` scope (fail closed).
            false,
        ),
    ] {
        rollout(&native, &lines);
        assert_eq!(usable(), expected, "one home: {name}");
    }
    // Two homes of the same connection: a later primary-only observation in one
    // home keeps the other home's still-live exhausted secondary window.
    rollout(
        &native,
        &[line(
            t1,
            json!({"secondary":window(100.0, live),"credits":none}),
        )],
    );
    rollout(&private, &[line(t2, json!({"primary":window(40.0, live)}))]);
    assert!(!usable(), "two homes: the exhausted secondary stays");
    // The same later observation of the secondary window itself does replace it.
    rollout(
        &private,
        &[line(t2, json!({"secondary":window(40.0, live)}))],
    );
    assert!(usable(), "two homes: the newer secondary replaces it");
    // A later credits-only unlimited line in the other home covers the 100% window.
    rollout(
        &native,
        &[line(
            t1,
            json!({"primary":window(100.0, live),"credits":none}),
        )],
    );
    rollout(&private, &[line(t2, json!({"credits":unlimited}))]);
    assert!(usable(), "two homes: newer unlimited credits-only covers");
    // And a later credits-only none does not.
    rollout(
        &native,
        &[line(
            t1,
            json!({"primary":window(100.0, live),"credits":unlimited}),
        )],
    );
    rollout(&private, &[line(t2, json!({"credits":none}))]);
    assert!(!usable(), "two homes: newer no-credits line removes cover");
}

/// The observation contract fixtures: the two Codex homes of one connection
/// (the owner's native directory and the connection-private `CODEX_HOME`) with
/// explicit file times, read through the real menu and automatic routing.
struct Homes {
    f: Fixture,
}
const T0: &str = "2026-11-12T09:59:00.000Z";
const T1: &str = "2026-11-12T10:00:00.000Z";
const T2: &str = "2026-11-12T10:01:00.000Z";
const LIVE: f64 = 4102444800.0;
impl Homes {
    fn new() -> Self {
        let f = Fixture::new();
        let mut rules = f.parity();
        rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
        f.write("config/cortex/routing.json", &rules);
        Self { f }
    }
    fn native(&self) -> PathBuf {
        self.f.base.join("credentials")
    }
    fn private(&self) -> PathBuf {
        self.f
            .base
            .join("state/cortex/engine-private/cn_fixture/codex-home")
    }
    fn clear(&self) {
        for home in [self.native(), self.private()] {
            let _ = std::fs::remove_dir_all(home.join("sessions"));
        }
    }
    /// One rollout file with an explicit modification time (epoch seconds).
    fn put(&self, home: &Path, file: &str, mtime: u64, lines: &[String]) {
        let day = home.join("sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join(file);
        std::fs::write(&path, lines.join("\n")).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime))
            .unwrap();
    }
    fn one(&self, home: &Path, lines: &[String]) {
        self.put(home, "rollout.jsonl", 1_000, lines);
    }
    /// The Codex route's menu entry: the real state and the credit-neutral band.
    fn menu_entry(&self) -> Value {
        let evidence = cortex_core::routing::Evidence::default();
        let menu = self.f.load().unwrap().menu(&evidence).unwrap();
        menu["tiers"]["standard"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["model"] == "sol")
            .unwrap()
            .clone()
    }
    /// Whether the exhausted-or-not Codex route is selectable; the menu and the
    /// automatic route must agree, and a refused route is never credit-neutral.
    fn usable(&self) -> bool {
        let evidence = cortex_core::routing::Evidence::default();
        let entry = self.menu_entry();
        let menu_usable = entry["state"] == "available";
        let automatic = self
            .f
            .load()
            .unwrap()
            .choose("worker-code-reviewer", &json!({}), &evidence, false, None)
            .is_ok_and(|s| s.engine() == "codex-acp");
        assert_eq!(menu_usable, automatic, "menu agrees with routing: {entry}");
        if !menu_usable {
            assert_ne!(entry["quota"]["band"], "covered", "{entry}");
            assert_ne!(entry["quota"]["credits"], "sufficient", "{entry}");
        }
        automatic
    }
}
fn limits_line(stamp: &str, scope: Option<&str>, mut limits: Value) -> String {
    if let Some(scope) = scope {
        limits["limit_id"] = json!(scope);
    }
    json!({"timestamp":stamp,"payload":{"rate_limits":limits}}).to_string()
}
fn full(used: f64) -> Value {
    json!({"used_percent":used,"resets_at":LIVE})
}
fn unlimited() -> Value {
    json!({"has_credits":true,"unlimited":true,"balance":null})
}
fn no_credits() -> Value {
    json!({"has_credits":false,"unlimited":false,"balance":"0"})
}

/// Negative control 1: a credit signal of another (or an unidentified) limit
/// scope never covers the plan scope that is at 100%, whichever home carries which
/// record and however the records are ordered.
#[test]
fn credits_of_a_different_limit_scope_never_cover_the_exhausted_plan_across_homes() {
    let h = Homes::new();
    let scopes: [(Option<&str>, Option<&str>); 4] = [
        (Some("codex"), Some("other")),
        (Some("other"), Some("codex")),
        (Some("codex"), None),
        (None, Some("codex")),
    ];
    for (plan_scope, credit_scope) in scopes {
        for plan_in_native in [true, false] {
            for credit_newer in [true, false] {
                let (plan_home, credit_home) = if plan_in_native {
                    (h.native(), h.private())
                } else {
                    (h.private(), h.native())
                };
                let (plan_at, credit_at) = if credit_newer { (T1, T2) } else { (T1, T0) };
                h.clear();
                h.one(
                    &plan_home,
                    &[limits_line(
                        plan_at,
                        plan_scope,
                        json!({"primary":full(100.0)}),
                    )],
                );
                h.one(
                    &credit_home,
                    &[limits_line(
                        credit_at,
                        credit_scope,
                        json!({"credits":unlimited()}),
                    )],
                );
                assert!(
                    !h.usable(),
                    "plan {plan_scope:?} credits {credit_scope:?} plan_in_native {plan_in_native} credit_newer {credit_newer}"
                );
            }
        }
    }
}

/// Negative control 1b: the newest scope has no windows (a different scope's
/// credit-only line, even the newest record) and so can neither erase the other
/// scope's 100% evidence nor invent headroom for it, in one home or across homes.
#[test]
fn a_newest_scope_without_windows_neither_erases_the_plan_evidence_nor_adds_headroom() {
    let h = Homes::new();
    h.one(
        &h.native(),
        &[
            limits_line(
                T1,
                Some("codex"),
                json!({"primary":full(100.0),"credits":no_credits()}),
            ),
            limits_line(T2, Some("other"), json!({"credits":unlimited()})),
        ],
    );
    assert!(
        !h.usable(),
        "one home: another scope's newest credits-only line"
    );
    h.clear();
    h.one(
        &h.native(),
        &[limits_line(
            T1,
            Some("codex"),
            json!({"primary":full(100.0)}),
        )],
    );
    h.one(
        &h.private(),
        &[limits_line(
            T2,
            Some("other"),
            json!({"credits":unlimited()}),
        )],
    );
    assert!(
        !h.usable(),
        "two homes: another scope's newest credits-only line"
    );
}

/// Negative control 2: for the same connection and the same scope an explicit
/// newer unknown credit state (null, malformed, incomplete) displaces an older
/// unlimited signal, across homes and within one home, in both orientations.
#[test]
fn a_newer_unknown_credit_state_displaces_older_unlimited_credits_across_homes() {
    let h = Homes::new();
    let shapes = [
        ("null", Value::Null),
        ("malformed flag", json!({"has_credits":"yes"})),
        ("missing unlimited", json!({"has_credits":true})),
        ("not an object", json!("garbage")),
    ];
    for (name, shape) in shapes {
        for old_in_native in [true, false] {
            let (old_home, new_home) = if old_in_native {
                (h.native(), h.private())
            } else {
                (h.private(), h.native())
            };
            h.clear();
            h.one(
                &old_home,
                &[limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":unlimited()}),
                )],
            );
            h.one(
                &new_home,
                &[limits_line(
                    T2,
                    Some("codex"),
                    json!({"credits":shape.clone()}),
                )],
            );
            assert!(
                !h.usable(),
                "{name}, old unlimited in native {old_in_native}"
            );
        }
        h.clear();
        h.put(
            &h.native(),
            "rollout.jsonl",
            1_000,
            &[
                limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":unlimited()}),
                ),
                limits_line(T2, Some("codex"), json!({"credits":shape})),
            ],
        );
        assert!(!h.usable(), "{name}, one home");
    }
}

/// Negative control 3a: file modification time only bounds the scanned file set;
/// the newest explicit "none" by record time wins even when its file is the older
/// one, in either file-time orientation and either home.
#[test]
fn record_time_not_file_time_orders_a_newer_explicit_no_credit_signal() {
    let h = Homes::new();
    for home_native in [true, false] {
        let home = if home_native { h.native() } else { h.private() };
        for old_file_is_newer in [true, false] {
            let (a_time, b_time) = if old_file_is_newer {
                (2_000, 1_000)
            } else {
                (1_000, 2_000)
            };
            h.clear();
            h.put(
                &home,
                "a.jsonl",
                a_time,
                &[limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":unlimited()}),
                )],
            );
            h.put(
                &home,
                "b.jsonl",
                b_time,
                &[limits_line(
                    T2,
                    Some("codex"),
                    json!({"credits":no_credits()}),
                )],
            );
            assert!(
                !h.usable(),
                "native {home_native}, old file newer {old_file_is_newer}"
            );
        }
    }
}

/// Negative control 3b: the independently newest window value by record time wins
/// over a value read from a file with a later modification time, both ways.
#[test]
fn record_time_not_file_time_orders_independently_newer_window_values() {
    let h = Homes::new();
    for home_native in [true, false] {
        let home = if home_native { h.native() } else { h.private() };
        for old_file_is_newer in [true, false] {
            let (a_time, b_time) = if old_file_is_newer {
                (2_000, 1_000)
            } else {
                (1_000, 2_000)
            };
            // The older record says 100%, the newer one 40%: usable.
            h.clear();
            h.put(
                &home,
                "a.jsonl",
                a_time,
                &[limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":no_credits()}),
                )],
            );
            h.put(
                &home,
                "b.jsonl",
                b_time,
                &[limits_line(
                    T2,
                    Some("codex"),
                    json!({"primary":full(40.0)}),
                )],
            );
            assert!(
                h.usable(),
                "newer 40% native {home_native} old file newer {old_file_is_newer}"
            );
            // The reverse record order: the newer record says 100%: refused.
            h.clear();
            h.put(
                &home,
                "a.jsonl",
                a_time,
                &[limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(40.0)}),
                )],
            );
            h.put(
                &home,
                "b.jsonl",
                b_time,
                &[limits_line(
                    T2,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":no_credits()}),
                )],
            );
            assert!(
                !h.usable(),
                "newer 100% native {home_native} old file newer {old_file_is_newer}"
            );
            // A newer none and an independently newer secondary value together.
            h.clear();
            h.put(
                &home,
                "a.jsonl",
                a_time,
                &[limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"secondary":full(100.0),"credits":unlimited()}),
                )],
            );
            h.put(
                &home,
                "b.jsonl",
                b_time,
                &[limits_line(
                    T2,
                    Some("codex"),
                    json!({"primary":full(40.0),"credits":no_credits()}),
                )],
            );
            assert!(!h.usable(), "newer none keeps the older secondary 100%: native {home_native} old file newer {old_file_is_newer}");
        }
    }
}

/// Positive controls: valid same-scope sparse observations still combine across
/// the two homes (explicit scope and unidentified scope alike), a newer absent
/// credit field never erases the older signal, and observed applicable unlimited
/// credits still neutralise the hot ranking and allow selection at 100%.
#[test]
fn valid_same_scope_observations_still_combine_across_homes() {
    let h = Homes::new();
    for scope in [Some("codex"), None] {
        for native_older in [true, false] {
            let (old, new) = if native_older {
                (h.native(), h.private())
            } else {
                (h.private(), h.native())
            };
            let name = format!("scope {scope:?} native older {native_older}");
            // A later primary-only observation keeps the other home's secondary 100%.
            h.clear();
            h.one(
                &old,
                &[limits_line(
                    T1,
                    scope,
                    json!({"secondary":full(100.0),"credits":no_credits()}),
                )],
            );
            h.one(
                &new,
                &[limits_line(T2, scope, json!({"primary":full(40.0)}))],
            );
            assert!(!h.usable(), "{name}: the exhausted secondary stays");
            // The newer secondary itself replaces it.
            h.clear();
            h.one(
                &old,
                &[limits_line(
                    T1,
                    scope,
                    json!({"secondary":full(100.0),"credits":no_credits()}),
                )],
            );
            h.one(
                &new,
                &[limits_line(T2, scope, json!({"secondary":full(40.0)}))],
            );
            assert!(h.usable(), "{name}: the newer secondary replaces it");
            // A later credits-only unlimited line in the other home covers the 100% plan.
            h.clear();
            h.one(
                &old,
                &[limits_line(
                    T1,
                    scope,
                    json!({"primary":full(100.0),"credits":no_credits()}),
                )],
            );
            h.one(
                &new,
                &[limits_line(T2, scope, json!({"credits":unlimited()}))],
            );
            assert!(h.usable(), "{name}: newer unlimited credits-only covers");
            let entry = h.menu_entry();
            assert_eq!(entry["quota"]["band"], "covered", "{name}: {entry}");
            assert_eq!(entry["quota"]["credits"], "sufficient", "{name}");
            assert_eq!(
                entry["quota"]["used_percent"], 100.0,
                "{name}: raw usage stays"
            );
            // A later credits-only none does not.
            h.clear();
            h.one(
                &old,
                &[limits_line(
                    T1,
                    scope,
                    json!({"primary":full(100.0),"credits":unlimited()}),
                )],
            );
            h.one(
                &new,
                &[limits_line(T2, scope, json!({"credits":no_credits()}))],
            );
            assert!(!h.usable(), "{name}: newer none removes cover");
            // A later observation without a credit field keeps the older unlimited signal.
            h.clear();
            h.one(
                &old,
                &[limits_line(
                    T1,
                    scope,
                    json!({"primary":full(100.0),"credits":unlimited()}),
                )],
            );
            h.one(
                &new,
                &[limits_line(T2, scope, json!({"primary":full(100.0)}))],
            );
            assert!(h.usable(), "{name}: an absent credit field erases nothing");
        }
    }
    // A purchased balance covers a 100% window while it remains; a spent one does not.
    h.clear();
    h.one(&h.native(), &[limits_line(T1, Some("codex"), json!({"primary":full(100.0),"credits":{"has_credits":true,"unlimited":false,"balance":"5000"}}))]);
    assert!(h.usable(), "a purchased balance is coverage");
    assert_eq!(h.menu_entry()["quota"]["credits"], "sufficient");
    assert_eq!(h.menu_entry()["quota"]["credits_basis"], "balance");
    h.clear();
    h.one(&h.native(), &[limits_line(T1, Some("codex"), json!({"primary":full(100.0),"credits":{"has_credits":true,"unlimited":false,"balance":"0"}}))]);
    assert!(!h.usable(), "a spent balance is not coverage");
}

// ---- Regression fixtures for the scope-ranking review findings (credit_red_fixtures) ----

impl Homes {
    /// The connection's authenticated Codex CLI usage cache (default `codex` scope).
    fn cache(&self, windows: Value) {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(self.f.base.join("state/cortex/quota"))
            .unwrap();
        self.f.write("state/cortex/quota/cn_fixture.json", &windows);
    }
    /// A CLI cache whose live primary window of the default scope is at 100%.
    fn cache_full_primary(&self) {
        self.cache(json!({
            "primary":{"source":"cli","observed_at":1800000000,"used":100.0,"resets_at":LIVE}
        }));
    }
    /// The menu entry's raw usage, band and credit state, for failure messages.
    fn describe(&self) -> String {
        self.menu_entry()["quota"].to_string()
    }
}

/// Review finding 1: a credits-only record of another limit scope must never cover
/// a 100% window that comes from the CLI usage cache (default `codex` scope).
#[test]
fn cli_cache_window_is_not_covered_by_another_scopes_credits() {
    let h = Homes::new();
    for credit_scope in [Some("spark"), Some("other")] {
        for in_native in [true, false] {
            h.clear();
            h.cache_full_primary();
            let home = if in_native { h.native() } else { h.private() };
            h.one(
                &home,
                &[limits_line(
                    T1,
                    credit_scope,
                    json!({"credits":unlimited()}),
                )],
            );
            let name = format!("credits scope {credit_scope:?} in native {in_native}");
            let entry = h.menu_entry();
            assert_eq!(
                entry["quota"]["used_percent"], 100.0,
                "{name}: raw usage stays: {entry}"
            );
            assert_ne!(
                entry["quota"]["band"], "covered",
                "{name}: not covered: {entry}"
            );
            assert_ne!(entry["quota"]["credits"], "sufficient", "{name}: {entry}");
            assert_ne!(
                entry["state"], "available",
                "{name}: menu excludes Codex: {entry}"
            );
            assert!(
                !h.usable(),
                "{name}: automatic routing excludes Codex: {}",
                h.describe()
            );
        }
    }
}

/// Review finding 1, positive control: credits of the same scope as the cache
/// window (the default `codex` scope) do cover it, and the raw 100% stays visible.
#[test]
fn cli_cache_window_is_covered_by_same_scope_credits() {
    let h = Homes::new();
    for in_native in [true, false] {
        h.clear();
        h.cache_full_primary();
        let home = if in_native { h.native() } else { h.private() };
        h.one(
            &home,
            &[limits_line(
                T1,
                Some("codex"),
                json!({"credits":unlimited()}),
            )],
        );
        let name = format!("native {in_native}");
        assert!(
            h.usable(),
            "{name}: same-scope unlimited credits cover: {}",
            h.describe()
        );
        let entry = h.menu_entry();
        assert_eq!(entry["quota"]["band"], "covered", "{name}: {entry}");
        assert_eq!(entry["quota"]["credits"], "sufficient", "{name}: {entry}");
        assert_eq!(
            entry["quota"]["used_percent"], 100.0,
            "{name}: raw usage stays: {entry}"
        );
    }
}

/// Review finding 1, negative control for the same scope: a newer explicit
/// no-credit observation of the cache window's own scope removes the cover.
#[test]
fn cli_cache_window_is_not_covered_after_a_newer_same_scope_no_credit_record() {
    let h = Homes::new();
    for in_native in [true, false] {
        h.clear();
        h.cache_full_primary();
        let home = if in_native { h.native() } else { h.private() };
        h.one(
            &home,
            &[
                limits_line(T1, Some("codex"), json!({"credits":unlimited()})),
                limits_line(T2, Some("codex"), json!({"credits":no_credits()})),
            ],
        );
        assert!(!h.usable(), "native {in_native}: {}", h.describe());
    }
}

/// Review finding 2: an expired window of a newer other scope never erases an
/// older scope's still-live 100% window, in either home orientation and within one
/// home, with and without an explicit no-credit record on the older scope.
#[test]
fn an_expired_window_of_another_scope_never_erases_a_live_exhausted_window() {
    let h = Homes::new();
    let expired = json!({"used_percent":5.0,"resets_at":1.0});
    for credits in [None, Some(no_credits())] {
        let mut older = json!({"secondary":full(100.0)});
        if let Some(credits) = credits.clone() {
            older["credits"] = credits;
        }
        let older_line = limits_line(T1, Some("codex"), older);
        let newer_line = limits_line(T2, Some("spark"), json!({"primary":expired}));
        for native_older in [true, false] {
            let (old_home, new_home) = if native_older {
                (h.native(), h.private())
            } else {
                (h.private(), h.native())
            };
            h.clear();
            h.one(&old_home, &[older_line.clone()]);
            h.one(&new_home, &[newer_line.clone()]);
            assert!(
                !h.usable(),
                "two homes, credits {credits:?}, native older {native_older}: {}",
                h.describe()
            );
        }
        h.clear();
        h.one(&h.native(), &[older_line.clone(), newer_line.clone()]);
        assert!(
            !h.usable(),
            "one home, credits {credits:?}: {}",
            h.describe()
        );
    }
}

/// Review finding 2, variant: the newer other-scope window carries an out-of-range
/// percentage (counted as a window by the scanner, rejected by the policy).
#[test]
fn an_out_of_range_window_of_another_scope_never_erases_a_live_exhausted_window() {
    let h = Homes::new();
    for bad in [250.0, -5.0] {
        let older_line = limits_line(T1, Some("codex"), json!({"secondary":full(100.0)}));
        let newer_line = limits_line(T2, Some("spark"), json!({"primary":full(bad)}));
        for native_older in [true, false] {
            let (old_home, new_home) = if native_older {
                (h.native(), h.private())
            } else {
                (h.private(), h.native())
            };
            h.clear();
            h.one(&old_home, &[older_line.clone()]);
            h.one(&new_home, &[newer_line.clone()]);
            assert!(
                !h.usable(),
                "two homes, newer {bad}%, native older {native_older}: {}",
                h.describe()
            );
        }
        h.clear();
        h.one(&h.native(), &[older_line.clone(), newer_line.clone()]);
        assert!(!h.usable(), "one home, newer {bad}%: {}", h.describe());
    }
}

/// Review finding 2, controls that must stay green: an expired window of the same
/// scope never keeps a route exhausted (a newer valid same-scope window decides),
/// and when every window is expired or invalid nothing is left to exclude Codex.
#[test]
fn reset_and_invalid_windows_control_cases_stay_usable() {
    let h = Homes::new();
    let expired = json!({"used_percent":100.0,"resets_at":1.0});
    for native_older in [true, false] {
        let (old_home, new_home) = if native_older {
            (h.native(), h.private())
        } else {
            (h.private(), h.native())
        };
        // Same scope: the older 100% secondary already reset, a newer 40% primary.
        h.clear();
        h.one(
            &old_home,
            &[limits_line(
                T1,
                Some("codex"),
                json!({"secondary":expired,"credits":no_credits()}),
            )],
        );
        h.one(
            &new_home,
            &[limits_line(
                T2,
                Some("codex"),
                json!({"primary":full(40.0)}),
            )],
        );
        assert!(
            h.usable(),
            "same-scope reset, native older {native_older}: {}",
            h.describe()
        );
        // Different scopes, both expired: nothing live remains.
        h.clear();
        h.one(
            &old_home,
            &[limits_line(T1, Some("codex"), json!({"secondary":expired}))],
        );
        h.one(
            &new_home,
            &[limits_line(T2, Some("spark"), json!({"primary":expired}))],
        );
        assert!(
            h.usable(),
            "all windows expired, native older {native_older}: {}",
            h.describe()
        );
    }
}

// ---- End-to-end matrix: provider input -> cache -> scope merge -> eligibility -> ranking ----

use workspace_service::config_read_model::usage_refresh::{merge as cache_merge, parse_codex};

/// Epoch seconds of `T0`, `T1` and `T2`.
/// Three authenticated-read times a minute apart, a few minutes before now: the
/// provider observations are judged for freshness against the system clock.
fn e0() -> f64 {
    clock() - 400.0
}
fn e1() -> f64 {
    clock() - 340.0
}
fn e2() -> f64 {
    clock() - 280.0
}

fn cli_window(used: u64) -> Value {
    json!({"usedPercent":used,"windowDurationMins":10080,"resetsAt":LIVE as i64})
}
fn cli_unlimited() -> Value {
    json!({"hasCredits":true,"unlimited":true,"balance":null})
}
fn cli_none() -> Value {
    json!({"hasCredits":false,"unlimited":false,"balance":"0"})
}
/// The connection's Codex rollout file of the profile fixture, replaced by `lines`.
fn rollout_lines(f: &Fixture, lines: &[String]) {
    let day = f.base.join("credentials/sessions/2026/11/12");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(day.join("rollout.jsonl"), lines.join("\n")).unwrap();
}

impl Homes {
    /// Both homes and the CLI usage cache emptied.
    fn reset(&self) {
        self.clear();
        let _ = std::fs::remove_file(self.f.base.join("state/cortex/quota/cn_fixture.json"));
    }
    /// One authenticated read of the default bucket, exactly as the Codex app server
    /// answers it, through the real parser and the real cache merge at `now`. `None`
    /// when the parser refuses the response.
    fn cli_read(&self, now: f64, limits: Value) -> Option<Value> {
        let mut bucket = json!({"limitId":"codex"});
        for (key, value) in limits.as_object().unwrap() {
            bucket[key.as_str()] = value.clone();
        }
        let response = json!({"id":2,"result":{"rateLimits":bucket,"rateLimitsByLimitId":{}}});
        let parsed = parse_codex(&response, now)?;
        let path = self.f.base.join("state/cortex/quota/cn_fixture.json");
        let cache = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(json!({}));
        let merged = cache_merge(&cache, &parsed, now);
        self.cache(merged.clone());
        Some(merged)
    }
}

/// The credits object of the authenticated read is an observation of the same
/// bucket as its windows and is authoritative for the default scope: an explicit
/// no-credit or unknown state withdraws unlimited rollout coverage whatever the
/// rollout line time, an explicit unlimited state covers with or without rollout
/// credits, an omitted key erases nothing and leaves the rollout in force where no
/// authenticated credit state is known.
#[test]
fn authenticated_read_credits_merge_with_rollout_credits_by_time_within_one_scope() {
    let h = Homes::new();
    let unlimited_at_t1 = limits_line(T1, Some("codex"), json!({"credits":unlimited()}));
    let none_at_t2 = limits_line(T2, Some("codex"), json!({"credits":no_credits()}));
    // (name, rollout lines, authenticated read time, its limits, route usable)
    let cases: Vec<(&str, Vec<String>, f64, Value, bool)> = vec![
        (
            "a newer explicit no-credit read withdraws older unlimited rollout credits",
            vec![unlimited_at_t1.clone()],
            e2(),
            json!({"primary":cli_window(100),"credits":cli_none()}),
            false,
        ),
        (
            "a newer explicit null (unknown) read withdraws them",
            vec![unlimited_at_t1.clone()],
            e2(),
            json!({"primary":cli_window(100),"credits":null}),
            false,
        ),
        (
            "a newer malformed credits object withdraws them",
            vec![unlimited_at_t1.clone()],
            e2(),
            json!({"primary":cli_window(100),"credits":{"hasCredits":"yes"}}),
            false,
        ),
        (
            "a newer purchased balance replaces them and covers",
            vec![unlimited_at_t1.clone()],
            e2(),
            json!({"primary":cli_window(100),"credits":{"hasCredits":true,"unlimited":false,"balance":"5000"}}),
            true,
        ),
        (
            "an omitted credits key erases nothing",
            vec![unlimited_at_t1.clone()],
            e2(),
            json!({"primary":cli_window(100)}),
            true,
        ),
        (
            "a rollout line, however recent, never restores credits the read withdrew",
            vec![unlimited_at_t1.clone()],
            e0(),
            json!({"primary":cli_window(100),"credits":cli_none()}),
            false,
        ),
        (
            "an explicit unlimited read covers with no rollout credits at all",
            vec![],
            e2(),
            json!({"primary":cli_window(100),"credits":cli_unlimited()}),
            true,
        ),
        (
            "an unlimited read stands against a later rollout no-credit record",
            vec![none_at_t2.clone()],
            e1(),
            json!({"primary":cli_window(100),"credits":cli_unlimited()}),
            true,
        ),
        (
            "an unlimited read replaces an older rollout no-credit record",
            vec![limits_line(
                T1,
                Some("codex"),
                json!({"credits":no_credits()}),
            )],
            e2(),
            json!({"primary":cli_window(100),"credits":cli_unlimited()}),
            true,
        ),
        (
            "unlimited without has_credits is a contradiction, not coverage",
            vec![],
            e2(),
            json!({"primary":cli_window(100),"credits":{"hasCredits":false,"unlimited":true,"balance":null}}),
            false,
        ),
        (
            "a read without credits and without rollout credits keeps the exhaustion",
            vec![],
            e2(),
            json!({"primary":cli_window(100)}),
            false,
        ),
    ];
    for (name, rollout, at, limits, usable) in cases {
        h.reset();
        if !rollout.is_empty() {
            h.one(&h.native(), &rollout);
        }
        h.cli_read(at, limits).expect(name);
        assert_eq!(h.usable(), usable, "{name}: {}", h.describe());
        let entry = h.menu_entry();
        assert_eq!(entry["quota"]["used_percent"], 100.0, "{name}: {entry}");
        if usable {
            assert_eq!(entry["quota"]["band"], "covered", "{name}: {entry}");
            assert_eq!(entry["quota"]["credits"], "sufficient", "{name}: {entry}");
        }
    }
}

/// Review finding 1, scope isolation: the credits of the authenticated read belong
/// to the default `codex` scope only. They never cover another scope's exhausted
/// window, and another scope's credits never cover the read's window.
#[test]
fn authenticated_read_credits_never_join_another_scope() {
    let h = Homes::new();
    for other in [Some("spark"), None] {
        // The read's own bucket is covered, but the other scope's live 100% is not.
        h.reset();
        h.one(
            &h.native(),
            &[limits_line(T1, other, json!({"primary":full(100.0)}))],
        );
        h.cli_read(
            e2(),
            json!({"primary":cli_window(40),"credits":cli_unlimited()}),
        )
        .unwrap();
        assert!(!h.usable(), "other scope {other:?}: {}", h.describe());
        // The other scope's unlimited credits do not cover the read's 100% window.
        h.reset();
        h.one(
            &h.native(),
            &[limits_line(T1, other, json!({"credits":unlimited()}))],
        );
        h.cli_read(
            e2(),
            json!({"primary":cli_window(100),"credits":cli_none()}),
        )
        .unwrap();
        assert!(
            !h.usable(),
            "other scope credits {other:?}: {}",
            h.describe()
        );
        h.reset();
        h.one(
            &h.native(),
            &[limits_line(T1, other, json!({"credits":unlimited()}))],
        );
        h.cli_read(e2(), json!({"primary":cli_window(100)}))
            .unwrap();
        assert!(
            !h.usable(),
            "other scope credits, no read credits {other:?}: {}",
            h.describe()
        );
    }
    // Control: both buckets covered by their own credits.
    h.reset();
    h.one(
        &h.native(),
        &[limits_line(
            T1,
            Some("spark"),
            json!({"primary":full(100.0),"credits":unlimited()}),
        )],
    );
    h.cli_read(
        e2(),
        json!({"primary":cli_window(100),"credits":cli_unlimited()}),
    )
    .unwrap();
    assert!(h.usable(), "{}", h.describe());
}

/// Review finding 1: credits of the authenticated read never lift a provider
/// refusal, in the menu and in automatic routing alike.
#[test]
fn authenticated_read_credits_never_lift_a_provider_refusal() {
    let h = Homes::new();
    h.reset();
    h.cli_read(
        e2(),
        json!({"primary":cli_window(40),"credits":cli_unlimited()}),
    )
    .unwrap();
    let evidence = cortex_core::routing::Evidence {
        unavailable: vec![
            json!({"connection_id":"cn_fixture","reason":"provider_quota_limited",
            "observed_at_ms":(e1() as i64) * 1000,"expires_at":"2100-01-01T00:00:00+00:00"}),
        ],
        ..Default::default()
    };
    let menu = h.f.load().unwrap().menu(&evidence).unwrap();
    let entry = menu["tiers"]["standard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["model"] == "sol")
        .unwrap();
    assert!(
        entry["state"]
            .as_str()
            .unwrap()
            .starts_with("unavailable_until:"),
        "{entry}"
    );
    let chosen =
        h.f.load()
            .unwrap()
            .choose("worker-code-reviewer", &json!({}), &evidence, false, None);
    assert!(!chosen.is_ok_and(|s| s.engine() == "codex-acp"));
}

/// Review finding 2: one unreadable window of the authenticated read (101%, negative,
/// a string, not an object) is dropped on its own after the response and scope are
/// validated; a valid live sibling stays, in either order, and reaches automatic
/// eligibility. A response with no readable window at all is still refused, and the
/// older cached value of an unreadable window stays (fail closed).
#[test]
fn one_unreadable_cli_window_never_erases_a_valid_live_sibling() {
    let h = Homes::new();
    let unreadable = [
        cli_window(101),
        json!({"usedPercent":-5,"windowDurationMins":10080,"resetsAt":LIVE as i64}),
        json!({"usedPercent":"33","windowDurationMins":10080,"resetsAt":LIVE as i64}),
        json!({"usedPercent":33,"windowDurationMins":0,"resetsAt":LIVE as i64}),
        json!(7),
    ];
    for bad in unreadable {
        for primary_is_bad in [true, false] {
            let pair = |credits: Option<Value>| {
                let mut limits = if primary_is_bad {
                    json!({"primary":bad.clone(),"secondary":cli_window(100)})
                } else {
                    json!({"primary":cli_window(100),"secondary":bad.clone()})
                };
                if let Some(credits) = credits {
                    limits["credits"] = credits;
                }
                limits
            };
            let name = format!("bad {bad}, primary is bad {primary_is_bad}");
            h.reset();
            h.cli_read(e2(), pair(None)).expect(&name);
            assert!(
                !h.usable(),
                "{name}: the valid 100% window excludes Codex: {}",
                h.describe()
            );
            assert_eq!(h.menu_entry()["quota"]["used_percent"], 100.0, "{name}");
            h.reset();
            h.cli_read(e2(), pair(Some(cli_unlimited()))).expect(&name);
            assert!(
                h.usable(),
                "{name}: unlimited credits cover it: {}",
                h.describe()
            );
        }
    }
    // No readable window at all: the whole response is refused.
    h.reset();
    assert!(h
        .cli_read(e2(), json!({"primary":cli_window(101)}))
        .is_none());
    assert!(h
        .cli_read(
            e2(),
            json!({"primary":cli_window(101),"secondary":cli_window(102)})
        )
        .is_none());
    // An unreadable window keeps the older cached value of that window.
    h.reset();
    h.cli_read(e1(), json!({"primary":cli_window(100)}))
        .unwrap();
    h.cli_read(
        e2(),
        json!({"primary":cli_window(101),"secondary":cli_window(10)}),
    )
    .unwrap();
    assert!(
        !h.usable(),
        "the older exhausted primary stays: {}",
        h.describe()
    );
    // A window the read no longer reports at all is removed, as before.
    h.cli_read(e2() + 400.0, json!({"secondary":cli_window(10)}))
        .unwrap();
    assert!(h.usable(), "{}", h.describe());
}

/// Review finding 2, through the real parser, cache and automatic eligibility. The
/// credit field of a recognized authenticated scope is independent of whether any
/// sibling window decodes: an explicit none, null, malformed or finite-balance state
/// revokes coverage even when no window in the response is readable, the cached
/// live window stays, and an omitted credit key neither revokes nor renews.
#[test]
fn an_unreadable_cli_window_set_never_keeps_a_revoked_credit_state_alive() {
    let h = Homes::new();
    let bad = || cli_window(101);
    let shapes = [
        json!({"primary":bad()}),
        json!({"primary":bad(),"secondary":Value::Null}),
        json!({"primary":bad(),"secondary":bad()}),
    ];
    // (name, credits, route usable afterwards)
    let cases: Vec<(&str, Option<Value>, bool)> = vec![
        ("explicit none", Some(cli_none()), false),
        ("explicit null", Some(Value::Null), false),
        ("malformed", Some(json!({"hasCredits":"yes"})), false),
        (
            "purchased balance",
            Some(json!({"hasCredits":true,"unlimited":false,"balance":"5000"})),
            true,
        ),
        (
            "spent balance",
            Some(json!({"hasCredits":true,"unlimited":false,"balance":"0"})),
            false,
        ),
        ("sufficient", Some(cli_unlimited()), true),
        ("omitted", None, true),
    ];
    for shape in &shapes {
        for (name, credits, usable) in &cases {
            // A covered, exhausted route first: a live 100% window and unlimited credits.
            h.reset();
            h.cli_read(
                e0(),
                json!({"primary":cli_window(100),"credits":cli_unlimited()}),
            )
            .unwrap();
            assert!(h.usable(), "{name}, {shape}: control: {}", h.describe());
            let mut limits = shape.clone();
            if let Some(credits) = credits {
                limits["credits"] = credits.clone();
            }
            let read = h.cli_read(e2(), limits);
            assert_eq!(read.is_some(), credits.is_some(), "{name}, {shape}");
            assert_eq!(h.usable(), *usable, "{name}, {shape}: {}", h.describe());
            // The cached live window was neither removed nor renewed.
            let entry = h.menu_entry();
            assert_eq!(
                entry["quota"]["used_percent"], 100.0,
                "{name}, {shape}: {entry}"
            );
            if *usable {
                assert_eq!(
                    entry["quota"]["band"], "covered",
                    "{name}, {shape}: {entry}"
                );
            }
        }
    }
    // The authenticated state outranks a rollout line, unreadable windows included.
    h.reset();
    h.one(
        &h.native(),
        &[limits_line(
            T1,
            Some("codex"),
            json!({"credits":unlimited()}),
        )],
    );
    h.cli_read(
        e1(),
        json!({"primary":cli_window(100),"credits":cli_unlimited()}),
    )
    .unwrap();
    assert!(h.usable(), "{}", h.describe());
    h.cli_read(e2(), json!({"primary":bad(),"credits":cli_none()}))
        .unwrap();
    assert!(!h.usable(), "{}", h.describe());
}

/// Review finding 3: a covered 100% is not a ranking value, an uncovered percentage
/// of another applicable scope still is, and the raw maximum stays the display
/// value. The route menu, the coordinator and the worker routing agree.
#[test]
fn a_covered_hundred_is_not_ranked_but_an_uncovered_window_of_another_scope_is() {
    let (f, mut rules) = profile_fixture();
    rules["engine_affinity"] = json!({"*":"none"});
    f.write("config/cortex/routing.json", &rules);
    let coordinator = || {
        f.load()
            .unwrap()
            .sprint_route("high")
            .unwrap()
            .expect("a route")
    };
    let worker = || {
        f.load()
            .unwrap()
            .choose(
                "worker-backend-dev",
                &json!({"complexity":"normal"}),
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    // The `codex` scope is at 100% with unlimited credits; the `spark` scope is at
    // `spark`% with no credits.
    let mixed = |spark: f64| {
        rollout_lines(
            &f,
            &[
                limits_line(
                    T1,
                    Some("codex"),
                    json!({"primary":full(100.0),"credits":unlimited()}),
                ),
                limits_line(T1, Some("spark"), json!({"primary":full(spark)})),
            ],
        )
    };
    for (spark, rival, codex_wins) in [
        (97.0, 98.0, true),
        (97.0, 96.0, false),
        (50.0, 60.0, true),
        (50.0, 40.0, false),
    ] {
        f.used("cn_claude", rival);
        mixed(spark);
        let name = format!("spark {spark}% against a {rival}% rival");
        let selected = coordinator();
        let expected = if codex_wins {
            "codex-acp"
        } else {
            "claude-agent-acp"
        };
        assert_eq!(
            selected["engine"], expected,
            "coordinator, {name}: {selected}"
        );
        if codex_wins {
            assert_eq!(
                selected["usedPercent"], 100.0,
                "display keeps the raw maximum, {name}"
            );
            assert_eq!(selected["creditCovered"], true, "display flag, {name}");
            assert_eq!(
                selected["resolution"]["selection"]["credit_covered"], true,
                "saved resolution, {name}"
            );
        }
        assert_eq!(worker().engine(), expected, "worker, {name}");
    }
    // The uncovered 100% counterpart stays excluded in both paths.
    f.used("cn_claude", 98.0);
    mixed(100.0);
    assert_eq!(coordinator()["engine"], "claude-agent-acp");
    assert_eq!(worker().engine(), "claude-agent-acp");
}

/// Review finding 3, menu: the band follows the comparable percentages, the displayed
/// usage and credit state stay those of the raw maximum, and an uncovered 100% of
/// another scope still makes the route exhausted.
#[test]
fn the_menu_band_follows_comparable_percentages_while_usage_shows_the_maximum() {
    let h = Homes::new();
    let covered = limits_line(
        T1,
        Some("codex"),
        json!({"primary":full(100.0),"credits":unlimited()}),
    );
    for (spark, band, usable) in [
        (50.0, "cool", true),
        (97.0, "hot", true),
        (100.0, "hot", false),
    ] {
        h.reset();
        h.one(
            &h.native(),
            &[
                covered.clone(),
                limits_line(T1, Some("spark"), json!({"primary":full(spark)})),
            ],
        );
        let entry = h.menu_entry();
        assert_eq!(h.usable(), usable, "spark {spark}: {entry}");
        assert_eq!(entry["quota"]["used_percent"], 100.0, "{entry}");
        assert_eq!(entry["quota"]["band"], band, "spark {spark}: {entry}");
        if usable {
            assert_eq!(entry["quota"]["credits"], "sufficient", "{entry}");
        } else {
            assert_ne!(entry["quota"]["credits"], "sufficient", "{entry}");
        }
    }
    // Wholly covered: neutral, never hot.
    h.reset();
    h.one(&h.native(), &[covered.clone()]);
    assert_eq!(h.menu_entry()["quota"]["band"], "covered");
}

/// Review finding 3, ordering: the same comparable percentage ranks a route the same
/// way in every path whatever the other scope's window order.
#[test]
fn the_ranking_percentage_does_not_depend_on_the_scope_order_or_home() {
    let (f, mut rules) = profile_fixture();
    rules["engine_affinity"] = json!({"*":"none"});
    f.write("config/cortex/routing.json", &rules);
    let coordinator = || {
        f.load()
            .unwrap()
            .sprint_route("high")
            .unwrap()
            .expect("a route")
    };
    f.used("cn_claude", 98.0);
    let covered = limits_line(
        T1,
        Some("codex"),
        json!({"primary":full(100.0),"credits":unlimited()}),
    );
    let spark = limits_line(T2, Some("spark"), json!({"primary":full(97.0)}));
    for lines in [
        vec![covered.clone(), spark.clone()],
        vec![spark.clone(), covered.clone()],
    ] {
        rollout_lines(&f, &lines);
        assert_eq!(coordinator()["engine"], "codex-acp");
    }
}

/// Review finding 3, boundary: a covered scope's 100% next to the same scope's cool
/// second window, and covered windows of both scopes, are wholly covered (neutral).
#[test]
fn wholly_covered_plans_are_neutral_whatever_their_scope_count() {
    let (f, mut rules) = profile_fixture();
    rules["engine_affinity"] = json!({"*":"none"});
    f.write("config/cortex/routing.json", &rules);
    let coordinator = || {
        f.load()
            .unwrap()
            .sprint_route("high")
            .unwrap()
            .expect("a route")
    };
    let baseline = {
        f.used("cn_claude", 10.0);
        f.used_with_credits(10.0, None);
        coordinator()["engine"].as_str().unwrap().to_owned()
    };
    for lines in [
        vec![limits_line(
            T1,
            Some("codex"),
            json!({"primary":full(100.0),"secondary":full(30.0),"credits":unlimited()}),
        )],
        vec![
            limits_line(
                T1,
                Some("codex"),
                json!({"primary":full(100.0),"credits":unlimited()}),
            ),
            limits_line(
                T1,
                Some("spark"),
                json!({"primary":full(99.0),"credits":unlimited()}),
            ),
        ],
    ] {
        for rival in [20.0, 80.0] {
            f.used("cn_claude", rival);
            rollout_lines(&f, &lines);
            assert_eq!(coordinator()["engine"], baseline.as_str(), "rival {rival}");
        }
    }
}

/// Review finding 3: with eleven equal-modification-time rollout files the file set
/// that is read must not depend on directory enumeration order. The newer same-scope
/// explicit no-credit record and the older 100% window both sit inside the ten
/// files a path tiebreak keeps (`a*`, `b*`, then eight `c*` fillers; the last
/// filler is the one cut), so the decision is the fail-closed one in every case.
#[test]
fn equal_mtime_ten_file_cutoff_is_deterministic_and_fail_closed() {
    let h = Homes::new();
    for k in 0..24 {
        for reversed in [false, true] {
            for in_native in [true, false] {
                let home = if in_native { h.native() } else { h.private() };
                h.clear();
                let mut files: Vec<(String, Vec<String>)> = vec![
                    (
                        format!("a-{k:02}.jsonl"),
                        vec![limits_line(
                            T1,
                            Some("codex"),
                            json!({"primary":full(100.0),"credits":unlimited()}),
                        )],
                    ),
                    (
                        format!("b-{k:02}.jsonl"),
                        vec![limits_line(
                            T2,
                            Some("codex"),
                            json!({"credits":no_credits()}),
                        )],
                    ),
                ];
                for i in 0..9 {
                    files.push((
                        format!("c-{k:02}-{i}.jsonl"),
                        vec![json!({"type":"noise","i":i}).to_string()],
                    ));
                }
                if reversed {
                    files.reverse();
                }
                for (name, lines) in &files {
                    h.put(&home, name, 1_000, lines);
                }
                assert!(
                    !h.usable(),
                    "variant {k}, reversed creation {reversed}, native {in_native}: {}",
                    h.describe()
                );
            }
        }
    }
}

#[test]
fn escalation_quota_failover_stays_at_the_target_tier_then_one_adjacent_tier() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["models"]["claude-agent-acp"]["policy"]["opus"]["preferred_for"] = json!(["design"]);
    // A flagship is not a failover for deep work even if cross-listed as deep.
    rules["models"]["claude-agent-acp"]["tiers"]["opus"] = json!(["flagship", "deep"]);
    f.used("cn_fixture", 100.0);
    for (placement, expected) in [
        (json!(["deep", "standard"]), Some("deep")),
        (json!("standard"), Some("standard")),
        (json!("light"), None),
    ] {
        rules["models"]["claude-agent-acp"]["tiers"]["sonnet"] = placement;
        f.write("config/cortex/routing.json", &rules);
        let selected = f.load().unwrap().choose(
            "worker-qa-engineer",
            &json!({}),
            &Default::default(),
            true,
            Some("codex-acp"),
        );
        if let Some(tier) = expected {
            let selected = selected.unwrap();
            assert_eq!(selected.model(), "sonnet");
            assert_eq!(selected.basis, "auto:availability_failover");
            assert_eq!(selected.decision["basis"], "availability_failover");
            assert_eq!(
                selected.decision["availability_failover"]["target_tier"],
                "deep"
            );
            assert_eq!(
                selected.decision["availability_failover"]["fallback_tier"],
                tier
            );
            assert_eq!(
                selected.decision["availability_failover"]["unavailable_listed_routes"][0]
                    ["reason"],
                "quota_exhausted"
            );
        } else {
            assert_eq!(code(selected), "no_model_listed_for_work_kind");
        }
    }
}

#[test]
fn mandatory_review_uses_an_available_configured_engine_after_an_outage() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    let resolver = f.load().unwrap();
    let sonnet = resolver
        .choose(
            "worker-code-reviewer",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(sonnet.model(), "sonnet");
    for reason in [
        "engine_authentication_required",
        "provider_outage",
        "quality_failure",
    ] {
        let evidence = cortex_core::routing::Evidence {
            unavailable: vec![json!({"connection_id":sonnet.connection(),"reason":reason})],
            ..Default::default()
        };
        let selected = resolver.choose("worker-code-reviewer", &json!({}), &evidence, false, None);
        if reason == "quality_failure" {
            assert_eq!(code(selected), "no_model_listed_for_work_kind");
        } else {
            let selected = selected.unwrap();
            assert_eq!(selected.engine(), "codex-acp");
            assert_eq!(
                selected.decision["work_kind_policy"]["mode"],
                "availability_failover"
            );
            assert_eq!(selected.decision["review_route"]["rule"], "no_authors");
            let independent = resolver
                .choose(
                    "worker-code-reviewer",
                    &json!({"avoid_routes":[{"engine":"codex-acp","model":"sol","changes":1}]}),
                    &evidence,
                    false,
                    None,
                )
                .unwrap();
            assert_eq!(independent.model(), "luna");
            assert_eq!(
                independent.decision["review_route"]["rule"],
                "different_from_all_authors"
            );
        }
    }
    let registry = f.base.join("config/cortex/connections.json");
    let mut connections: Value =
        serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    connections["connections"]["cn_claude"]["auth_observed_at_ms"] = json!(5000);
    f.write("config/cortex/connections.json", &connections);
    let refreshed = f.load().unwrap();
    for (failed_at, expected) in [(4999, "claude-agent-acp"), (5001, "codex-acp")] {
        let evidence = cortex_core::routing::Evidence {
            unavailable: vec![
                json!({"connection_id":"cn_claude","reason":"engine_authentication_required","observed_at_ms":failed_at}),
            ],
            ..Default::default()
        };
        let selected = refreshed
            .choose("worker-code-reviewer", &json!({}), &evidence, false, None)
            .unwrap();
        assert_eq!(selected.engine(), expected);
    }
}

#[test]
fn escalation_quality_retry_reuses_the_only_listed_model_after_diversification() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["models"]["claude-agent-acp"]["policy"]["opus"]["preferred_for"] = json!(["design"]);
    f.write("config/cortex/routing.json", &rules);
    let selected = f
        .load()
        .unwrap()
        .choose(
            "worker-qa-engineer",
            &json!({"complexity":"high","avoid_routes":[{"engine":"codex-acp","model":"sol"}]}),
            &Default::default(),
            true,
            Some("codex-acp"),
        )
        .unwrap();
    assert_eq!(selected.model(), "sol");
    assert_eq!(selected.decision["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(selected.decision["work_kind_policy"]["mode"], "listed_only");
}

#[test]
fn strict_kind_routing_blocks_review_and_consultation_without_their_lists() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["pin"]["*"] = json!("codex-acp/sol");
    f.write("config/cortex/routing.json", &rules);
    let resolver = f.load().unwrap();
    for role in ["worker-code-reviewer", "worker-senior-consultant"] {
        for escalated in [false, true] {
            assert_eq!(
                code(resolver.choose(
                    role,
                    &json!({"work_kind":"testing"}),
                    &Default::default(),
                    escalated,
                    None,
                )),
                "no_model_listed_for_work_kind"
            );
        }
    }

    // A consultant is not substituted even if a design route has an exhausted quota.
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["design"]);
    rules["pin"] = json!({});
    f.used("cn_fixture", 100.0);
    f.write("config/cortex/routing.json", &rules);
    assert_eq!(
        code(f.load().unwrap().choose(
            "worker-senior-consultant",
            &json!({}),
            &Default::default(),
            false,
            None,
        )),
        "no_model_listed_for_work_kind"
    );
}

#[test]
fn escalation_ignores_off_kind_wildcard_but_preserves_exact_role_pin() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!(["design"]);
    rules["pin"]["*"] = json!("claude-agent-acp/sonnet");
    f.write("config/cortex/routing.json", &rules);
    let choose = |escalated| {
        f.load()
            .unwrap()
            .choose(
                "worker-qa-engineer",
                &json!({}),
                &Default::default(),
                escalated,
                None,
            )
            .unwrap()
    };
    for escalated in [false, true] {
        let selected = choose(escalated);
        assert_eq!(selected.model(), "sol");
        assert_eq!(selected.decision["wildcard_pin_status"], "ignored:off_kind");
        assert_eq!(selected.decision["work_kind_policy"]["mode"], "listed_only");
    }

    rules["pin"]["qa-engineer"] = rules["pin"]["*"].clone();
    f.write("config/cortex/routing.json", &rules);
    for escalated in [false, true] {
        let selected = choose(escalated);
        assert_eq!(selected.model(), "sonnet");
        assert_eq!(selected.decision["basis"], "pin");
    }

    // Preserve the normal-rung wildcard when no model targets testing.
    rules["pin"].as_object_mut().unwrap().remove("qa-engineer");
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["design"]);
    f.write("config/cortex/routing.json", &rules);
    let selected = choose(false);
    assert_eq!(selected.model(), "sonnet");
    assert_eq!(selected.decision["basis"], "pin");
}

#[test]
fn normal_rung_off_kind_wildcard_cannot_rescue_an_unusable_work_kind_list() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["pin"]["*"] = json!("claude-agent-acp/sonnet");
    f.write("config/cortex/routing.json", &rules);
    let resolver = f.load().unwrap();
    let evidence = cortex_core::routing::Evidence {
        unavailable: vec![json!({
            "connection_id":"cn_fixture","model":"sol","reason":"quality_failure"
        })],
        ..Default::default()
    };

    assert_eq!(
        code(resolver.choose("worker-qa-engineer", &json!({}), &evidence, false, None)),
        "no_model_listed_for_work_kind"
    );
    let preview = resolver
        .previews(
            &json!({"tasks":[{"id":"qa","role":"qa-engineer","model":"claude-agent-acp/sonnet"}]}),
            &evidence,
        )
        .unwrap();
    assert_eq!(
        preview[0]["preview_status"],
        "no_model_listed_for_work_kind"
    );
    assert!(preview[0]["preview_note"]
        .as_str()
        .unwrap()
        .starts_with("No usable model is listed for testing work"));
}

#[test]
fn escalation_stretch_reset_only_uses_usable_listed_lights() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["testing"]);
    rules["models"]["claude-agent-acp"]["tiers"]["sonnet"] = json!("light");
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["also_standard_for"] =
        json!(["testing"]);
    for (kind, used, tier) in [
        ("design", 0.0, "deep"),
        ("testing", 100.0, "deep"),
        ("testing", 0.0, "standard"),
    ] {
        rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!([kind]);
        f.used("cn_claude", used);
        f.write("config/cortex/routing.json", &rules);
        let selected = f
            .load()
            .unwrap()
            .choose(
                "worker-qa-engineer",
                &json!({}),
                &Default::default(),
                true,
                None,
            )
            .unwrap();
        assert_eq!(selected.decision["role_tier"], tier);
    }
}

#[test]
fn no_work_kind_list_keeps_automatic_tier_selection_and_is_audited() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["design"]);
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!(["review"]);
    f.write("config/cortex/routing.json", &rules);
    let selected = f
        .load()
        .unwrap()
        .choose(
            "worker-qa-engineer",
            &json!({}),
            &Default::default(),
            true,
            Some("codex-acp"),
        )
        .unwrap();
    assert_eq!(selected.model(), "sonnet");
    assert_eq!(selected.decision["tier"], "deep");
    assert_eq!(
        selected.decision["work_kind_policy"]["mode"],
        "no_owner_list"
    );
    assert_eq!(
        selected.decision["work_kind_policy"]["owner_list_exists"],
        false
    );
}

/// The owner's coordinator profile: Sonnet-like and Sol-like models with deep,
/// standard and light ranges, two flagship models with a low..high range, a
/// deep-only model, a legacy floor/max model and a model outside every tier.
fn profile_fixture() -> (Fixture, Value) {
    let f = Fixture::new();
    let mut registry = json!({"schema_version":1,"connections":{}});
    let mut rules = json!({"enabled":{},"models":{}});
    let three = json!(["deep", "standard", "light"]);
    f.routing_catalog(
        &mut registry,
        &mut rules,
        [
            (
                "claude-agent-acp",
                "cn_claude",
                vec![
                    ("opus", json!("flagship")),
                    ("sonnet", three.clone()),
                    ("deepish", json!("deep")),
                    ("untiered", Value::Null),
                ],
            ),
            (
                "codex-acp",
                "cn_fixture",
                vec![
                    ("astra", json!("flagship")),
                    ("sol", three),
                    ("legacy", json!("standard")),
                ],
            ),
        ],
    );
    rules["model_policy_version"] = json!(2);
    let claude = &mut rules["models"]["claude-agent-acp"];
    claude["tiers"].as_object_mut().unwrap().remove("untiered");
    claude["auto"] = json!(["opus", "sonnet", "deepish"]);
    let ranges = json!({"deep":{"min":"xhigh","max":"xhigh"},
        "standard":{"min":"high","max":"xhigh"},"light":{"min":"medium","max":"xhigh"}});
    let frontier = json!({"flagship":{"min":"low","max":"high"}});
    claude["policy"]["opus"]["tier_efforts"] = frontier.clone();
    claude["policy"]["sonnet"]["tier_efforts"] = ranges.clone();
    claude["policy"]["deepish"]["tier_efforts"] = json!({"deep":{"min":"xhigh","max":"xhigh"}});
    let codex = &mut rules["models"]["codex-acp"];
    codex["policy"]["astra"]["tier_efforts"] = frontier;
    codex["policy"]["sol"]["tier_efforts"] = ranges;
    codex["policy"]["legacy"]["effort_floor"] = json!("medium");
    codex["policy"]["legacy"]["max_effort"] = json!("high");
    f.write("config/cortex/routing.json", &rules);
    (f, rules)
}
fn route_of(f: &Fixture, connection: &str, model: &str) -> String {
    let snapshot: Value = serde_json::from_slice(
        &std::fs::read(
            f.base
                .join(format!("state/cortex/catalog/{connection}/cs_fixture.json")),
        )
        .unwrap(),
    )
    .unwrap();
    snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"]["model"] == model)
        .unwrap()["route"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}
fn tier_efforts(menu: &Value, tier: &str, route: &str) -> Value {
    menu["tiers"][tier]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["route"] == route)
        .unwrap_or_else(|| panic!("{route} is not in {tier}"))["efforts"]
        .clone()
}

#[test]
fn tier_effort_ranges_bound_each_tier_and_legacy_floor_and_max_are_unchanged() {
    let (f, _) = profile_fixture();
    let menu = f.load().unwrap().menu(&Default::default()).unwrap();
    let sonnet = "claude-agent-acp/sonnet";
    assert_eq!(tier_efforts(&menu, "deep", sonnet), json!(["xhigh"]));
    assert_eq!(
        tier_efforts(&menu, "standard", sonnet),
        json!(["high", "xhigh"])
    );
    assert_eq!(
        tier_efforts(&menu, "light", sonnet),
        json!(["medium", "high", "xhigh"])
    );
    assert_eq!(
        tier_efforts(&menu, "flagship", "claude-agent-acp/opus"),
        json!(["low", "medium", "high"])
    );
    // Without a range the floor and maximum still decide, as before.
    assert_eq!(
        tier_efforts(&menu, "standard", "codex-acp/legacy"),
        json!(["medium", "high"])
    );
    // A worker on the standard tier gets the tier target clamped into the range.
    let selected = f
        .load()
        .unwrap()
        .choose(
            "worker-general",
            &json!({"model":sonnet}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(selected.model(), "sonnet");
    assert_eq!(selected.parameters["thought_level"], "high");
}

#[test]
fn tier_effort_ranges_refuse_unsupported_inverted_or_unplaced_ranges() {
    let f = Fixture::new();
    // The default fixture route offers only `high`.
    let mut rules = f.rules();
    rules["models"]["codex-acp"]["policy"] =
        json!({"fixture-model":{"tier_efforts":{"light":{"min":"low","max":"high"}}}});
    f.write("config/cortex/routing.json", &rules);
    assert_eq!(
        code(f.load().unwrap().menu(&Default::default())),
        "model_effort_policy_unsupported"
    );
    for bad in [
        json!({"light":{"min":"high","max":"low"}}),
        json!({"deep":{"min":"low","max":"high"}}),
        json!({"light":{"min":"low"}}),
        json!({"light":{"min":"low","max":"ultra"}}),
        json!({}),
    ] {
        rules["models"]["codex-acp"]["policy"]["fixture-model"]["tier_efforts"] = bad.clone();
        f.write("config/cortex/routing.json", &rules);
        assert_eq!(code(f.load()), "invalid_routing_overrides", "{bad}");
    }
}

#[test]
fn coordinator_is_limited_to_profile_models_and_their_range_union() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let (f, _) = profile_fixture();
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let defaults = |model: &str, effort: &str| {
        f.write(
            "config/cortex/defaults.json",
            &json!({"defaults":{"coordinator":{"engine":"claude-agent-acp","model":model,
                "parameters":{"thought_level":effort}}}}),
        )
    };
    // A model outside every tier cannot coordinate, as default or as a task choice.
    defaults("untiered", "medium");
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    defaults("sonnet", "medium");
    let untiered = route_of(&f, "cn_claude", "untiered");
    assert_eq!(
        code(provider.task_route(&root, &json!({"model":untiered}))),
        "native_task_route_unavailable"
    );
    // Sonnet's ranges cover medium (light), so the Settings default stays.
    let selected = f.load().unwrap().coordinator().unwrap();
    assert_eq!(selected.parameters["thought_level"], "medium");
    // An effort outside the union moves to the nearest allowed level.
    let sonnet = route_of(&f, "cn_claude", "sonnet");
    let chosen = provider
        .task_route(&root, &json!({"model":sonnet,"effort":"low"}))
        .unwrap();
    assert_eq!(chosen.parameters["thought_level"], "medium");
    // A deep-only model with an xhigh range clamps the medium default to xhigh.
    defaults("deepish", "medium");
    let selected = f.load().unwrap().coordinator().unwrap();
    assert_eq!(selected.parameters["thought_level"], "xhigh");
    let pin = provider
        .coordinator_pin(&root, &json!({}))
        .unwrap()
        .unwrap();
    let pinned = provider.pinned_route(&root, &pin, Some("low")).unwrap();
    assert_eq!(pinned.parameters["thought_level"], "xhigh");
    let options = provider.options(&root, &json!({}));
    let thought = options
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "thought_level")
        .unwrap();
    assert_eq!(
        thought["options"],
        json!([{"value":"xhigh","name":"xhigh"}])
    );
    let models: Vec<_> = options
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "model")
        .unwrap()["options"]
        .to_string()
        .matches("untiered")
        .map(str::to_owned)
        .collect();
    assert!(models.is_empty(), "an untiered model is never offered");
    // The alternate coordinator stays inside the profile too.
    let alternate = provider
        .alternate_coordinator_pin(&root, &provider.task_route(&root, &json!({})).unwrap())
        .unwrap()
        .unwrap();
    assert_ne!(alternate["route_id"], json!(untiered));
}

/// A coordinator an automatic task runs on, and the alternate the runtime offers it,
/// respect the retained availability holds: a held route is never an alternate and
/// the automatic health check refuses to start on it, with the reason of the hold.
#[test]
fn an_automatic_coordinator_never_lands_on_or_starts_with_a_held_route() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let (f, _) = profile_fixture();
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    f.write(
        "config/cortex/defaults.json",
        &json!({"defaults":{"coordinator":{"engine":"claude-agent-acp","model":"sonnet",
            "parameters":{"thought_level":"medium"}}}}),
    );
    let current = provider.task_route(&root, &json!({})).unwrap();
    let first = provider
        .alternate_coordinator_pin(&root, &current)
        .unwrap()
        .unwrap();
    let first_route = provider.pinned_route(&root, &first, None).unwrap();
    let hold = |reason: &str| {
        json!({"connection_id":first_route.connection,"model":null,"reason":reason,
            "observed_at_ms":1,"expires_at":"2999-01-01T00:00:00+00:00"})
    };
    // The same route is offered with no hold and never once a hold applies to it.
    assert_eq!(
        provider
            .alternate_coordinator_pin_held(&root, &current, &[])
            .unwrap()
            .unwrap()["route_id"],
        first["route_id"]
    );
    let held = provider
        .alternate_coordinator_pin_held(&root, &current, &[hold("provider_outage")])
        .unwrap();
    if let Some(next) = held {
        let route = provider.pinned_route(&root, &next, None).unwrap();
        assert_ne!(route.connection, first_route.connection, "{next}");
    }
    // The automatic start check: healthy without holds, refused under a hold.
    provider
        .automatic_coordinator_health_held(&root, &first_route, &[])
        .unwrap();
    let outage = provider
        .automatic_coordinator_health_held(&root, &first_route, &[hold("provider_outage")])
        .unwrap_err();
    assert_eq!(outage.code(), "engine_unavailable");
    let auth = provider
        .automatic_coordinator_health_held(
            &root,
            &first_route,
            &[hold("engine_authentication_required")],
        )
        .unwrap_err();
    assert_eq!(auth.code(), "engine_authentication_required");
}

/// An automatic sprint member whose selected route is held is decided again on the
/// holds with its declared complexity as the floor: the route actually loaded is a
/// sufficient one, never a weaker (or unpriced legacy) alternate, and with no
/// sufficient route left there is none.
#[test]
fn a_held_sprint_route_is_replaced_by_a_sufficient_route_never_a_weaker_one() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let (f, _) = profile_fixture();
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let hold = |connection: &str, model: Value| {
        json!({"connection_id":connection,"model":model,"reason":"route_failure",
            "observed_at_ms":1,"expires_at":"2999-01-01T00:00:00+00:00"})
    };
    // Nothing held: the member's route is the cheapest sufficient Deep pair.
    let free = provider
        .sprint_coordinator_pin_held(&root, "high", &[])
        .unwrap()
        .unwrap();
    assert_eq!(free["route_id"], json!(route_of(&f, "cn_claude", "sonnet")));
    assert_eq!(free["parameters"]["thought_level"], "xhigh");
    // That route is held: another route that covers the requirement takes over
    // (the pool also holds Light and Standard models, which never do).
    let held = provider
        .sprint_coordinator_pin_held(&root, "high", &[hold("cn_claude", json!("sonnet"))])
        .unwrap()
        .expect("a sufficient alternate exists");
    assert_ne!(
        held["route_id"], free["route_id"],
        "the held route is never chosen"
    );
    assert_eq!(held["resolution"]["selection"]["sufficient"], true);
    let loaded = provider.pinned_route(&root, &held, None).unwrap();
    assert!(
        ["deepish", "sol", "astra", "opus"].contains(&loaded.model.as_str()),
        "a Deep-or-higher route is loaded, not {}",
        loaded.model
    );
    // Every route that covers the requirement is held: no route at all. The weaker
    // models (`legacy`, `untiered`, the Light placements) never take the member.
    let all_sufficient = [
        hold("cn_claude", json!("sonnet")),
        hold("cn_claude", json!("deepish")),
        hold("cn_claude", json!("opus")),
        hold("cn_fixture", json!("sol")),
        hold("cn_fixture", json!("astra")),
    ];
    assert!(provider
        .sprint_coordinator_pin_held(&root, "high", &all_sufficient)
        .unwrap()
        .is_none());
}

#[test]
fn sprint_routes_follow_complexity_tiers_ranges_and_provider_limits() {
    let (f, _) = profile_fixture();
    let route = |complexity: &str| f.load().unwrap().sprint_route(complexity).unwrap().unwrap();
    // High work targets Deep, not a flagship: the cheaper Deep model at its
    // placed effort covers it, so Opus is never considered.
    let high = route("high");
    assert_eq!(
        (
            high["engine"].as_str(),
            high["model"].as_str(),
            high["tier"].as_str()
        ),
        (Some("claude-agent-acp"), Some("sonnet"), Some("deep"))
    );
    assert_eq!(high["effort"], "xhigh");
    assert_eq!(high["routeId"], json!(route_of(&f, "cn_claude", "sonnet")));
    assert_eq!(high["resolution"]["selection"]["guard"], "excluded");
    assert_eq!(high["resolution"]["selection"]["cost_basis"], "prior");
    // Standard work (capability 3): `legacy` at its medium covers it exactly, so
    // it is the cheapest sufficient pair; Sonnet would need its high (capability 4).
    let normal = route("normal");
    assert_eq!(
        (normal["model"].as_str(), normal["tier"].as_str()),
        (Some("legacy"), Some("standard"))
    );
    assert_eq!(normal["effort"], "medium");
    let low = route("low");
    assert_eq!(
        (low["model"].as_str(), low["tier"].as_str()),
        (Some("sonnet"), Some("light"))
    );
    assert_eq!(low["effort"], "medium");
    // An exhausted provider is skipped: the other engine's model of the tier wins.
    f.used("cn_claude", 100.0);
    let high = route("high");
    assert_eq!(high["model"], "sol");
    assert_eq!(high["tier"], "deep");
    assert_eq!(high["effort"], "xhigh");
    assert_eq!(route("normal")["model"], "legacy");
    // A hot provider goes after a cool one.
    f.used("cn_claude", 96.0);
    f.used("cn_fixture", 20.0);
    assert_eq!(route("high")["model"], "sol");
    assert_eq!(route("high")["usedPercent"], 20.0);
    // With every provider used up, no sprint route exists: the member stays an
    // automatic one (its complexity is kept), decided again at dispatch.
    f.used("cn_claude", 100.0);
    f.used("cn_fixture", 100.0);
    let unmet = f.load().unwrap().sprint_route("high").unwrap().unwrap();
    assert_eq!(unmet, json!({"unmet":true,"complexity":"high"}));
    f.used("cn_fixture", 10.0);
    let mut rules: Value =
        serde_json::from_slice(&std::fs::read(f.base.join("config/cortex/routing.json")).unwrap())
            .unwrap();
    rules["deny"] = json!(["codex-acp/astra"]);
    f.write("config/cortex/routing.json", &rules);
    let high = route("high");
    assert_eq!(
        (high["model"].as_str(), high["tier"].as_str()),
        (Some("sol"), Some("deep"))
    );
    assert_eq!(high["effort"], "xhigh");
}

/// The owner's explicit coordinator list, apart from the worker tiers: Sonnet
/// keeps its worker tiers but is not listed; the untiered model and the
/// legacy one coordinate only at their listed categories and ranges.
fn coordinator_list_fixture() -> Fixture {
    let (f, mut rules) = profile_fixture();
    rules["coordinator_models"] = json!([
        {"engine":"claude-agent-acp","model":"untiered","tiers":{"standard":{"min":"low","max":"medium"}}},
        {"engine":"codex-acp","model":"legacy","tiers":{"flagship":{"min":"high","max":"xhigh"},
            "standard":{"min":"high","max":"high"}}},
        {"engine":"claude-agent-acp","model":"opus","tiers":{"light":{"min":"medium","max":"high"}}},
    ]);
    f.write("config/cortex/routing.json", &rules);
    f
}

#[test]
fn coordinator_models_list_replaces_worker_tiers_for_every_coordinator_choice() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = coordinator_list_fixture();
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let defaults = |model: &str, effort: &str| {
        f.write(
            "config/cortex/defaults.json",
            &json!({"defaults":{"coordinator":{"engine":"claude-agent-acp","model":model,
                "parameters":{"thought_level":effort}}}}),
        )
    };
    // Sonnet has worker tiers but is not listed: it cannot coordinate.
    defaults("sonnet", "high");
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    // A listed model without any worker tier coordinates, its effort moved
    // into the union of its listed ranges.
    defaults("untiered", "high");
    let selected = f.load().unwrap().coordinator().unwrap();
    assert_eq!(selected.model(), "untiered");
    assert_eq!(selected.parameters["thought_level"], "medium");
    let sonnet = route_of(&f, "cn_claude", "sonnet");
    assert_eq!(
        code(provider.task_route(&root, &json!({"model":sonnet}))),
        "native_task_route_unavailable"
    );
    let legacy = route_of(&f, "cn_fixture", "legacy");
    let chosen = provider
        .task_route(&root, &json!({"model":legacy,"effort":"low"}))
        .unwrap();
    assert_eq!(chosen.parameters["thought_level"], "high");
    let chosen = provider
        .task_route(&root, &json!({"model":legacy,"effort":"max"}))
        .unwrap();
    assert_eq!(chosen.parameters["thought_level"], "xhigh");
    // The ACP picker lists only the listed models, with the listed efforts.
    let options = provider.options(&root, &json!({}));
    let option = |id: &str| {
        options
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == id)
            .unwrap()["options"]
            .clone()
    };
    // (The picker lists the models of the current coordinator's connection.)
    let names: Vec<_> = option("model")
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["opus", "untiered"]);
    assert_eq!(
        option("thought_level"),
        json!([{"value":"low","name":"low"},{"value":"medium","name":"medium"}])
    );
    // Worker routing keeps its own tiers and ranges.
    let menu = f.load().unwrap().menu(&Default::default()).unwrap();
    assert_eq!(
        tier_efforts(&menu, "standard", "claude-agent-acp/sonnet"),
        json!(["high", "xhigh"])
    );
}

#[test]
fn sprint_routes_come_from_the_coordinator_list_ranked_by_provider_limits() {
    let f = coordinator_list_fixture();
    let route = |complexity: &str| f.load().unwrap().sprint_route(complexity).unwrap();
    // Normal work: Standard. Both listed Standard models have unknown usage;
    // the first configured one wins, at the Standard target inside its range.
    let normal = route("normal").unwrap();
    assert_eq!(
        (normal["model"].as_str(), normal["tier"].as_str()),
        (Some("untiered"), Some("standard"))
    );
    assert_eq!(normal["effort"], "medium");
    // `legacy` is placed at the flagship tier too, so it is a heavy pair: a
    // cool usage reading never lets it take work the Standard model covers.
    f.used("cn_fixture", 30.0);
    assert_eq!(route("normal").unwrap()["model"], "untiered");
    // A used-up provider is skipped: only the heavy pair is left, and it is
    // the only one that can serve ("needs_flagship"), at its lowest effort.
    f.used("cn_claude", 100.0);
    let normal = route("normal").unwrap();
    assert_eq!(
        (normal["model"].as_str(), normal["effort"].as_str()),
        (Some("legacy"), Some("high"))
    );
    assert_eq!(normal["resolution"]["selection"]["guard"], "needs_flagship");
    // A hot provider still serves work its model covers (hot only orders
    // equally sufficient pairs); a heavy pair is not spent on it.
    f.used("cn_claude", 96.0);
    f.used("cn_fixture", 30.0);
    assert_eq!(route("normal").unwrap()["model"], "untiered");
    f.used("cn_claude", 10.0);
    assert_eq!(route("normal").unwrap()["model"], "untiered");
    // High work targets Deep (capability 6): only the heavy pair covers it.
    let high = route("high").unwrap();
    assert_eq!(
        (
            high["model"].as_str(),
            high["tier"].as_str(),
            high["effort"].as_str()
        ),
        (Some("legacy"), Some("deep"), Some("high"))
    );
    assert_eq!(high["resolution"]["selection"]["guard"], "needs_flagship");
    // Low work: Light from the list, inside its range.
    let low = route("low").unwrap();
    assert_eq!(
        (
            low["model"].as_str(),
            low["tier"].as_str(),
            low["effort"].as_str()
        ),
        (Some("opus"), Some("light"), Some("medium"))
    );
    // No listed model of the tiers tried is usable: no sprint route, and the member
    // stays an automatic one (`unmet`) instead of taking a weaker default.
    f.used("cn_fixture", 100.0);
    assert_eq!(
        route("high"),
        Some(json!({"unmet":true,"complexity":"high"}))
    );
}

#[test]
fn coordinator_models_refuse_invalid_lists_and_unsupported_ranges() {
    let (f, rules) = profile_fixture();
    let entry = |tiers: Value| json!({"engine":"codex-acp","model":"sol","tiers":tiers});
    let range = json!({"standard":{"min":"low","max":"high"}});
    for bad in [
        json!([]),
        json!({}),
        json!([entry(json!({}))]),
        json!([entry(json!({"standard":{"min":"high","max":"low"}}))]),
        json!([entry(json!({"frontier":{"min":"low","max":"high"}}))]),
        json!([entry(json!({"standard":{"min":"low","max":"ultra"}}))]),
        json!([entry(json!({"standard":{"min":"low"}}))]),
        json!([entry(range.clone()), entry(range.clone())]),
        json!([{"engine":"gemini","model":"sol","tiers":range}]),
        json!([{"engine":"codex-acp","model":"has space","tiers":range}]),
        json!([{"engine":"codex-acp","model":"sol","tiers":range,"extra":true}]),
    ] {
        let mut r = rules.clone();
        r["coordinator_models"] = bad.clone();
        f.write("config/cortex/routing.json", &r);
        assert_eq!(code(f.load()), "invalid_routing_overrides", "{bad}");
    }
    // A range whose bound the route does not offer is refused, never
    // substituted: the model cannot coordinate at it.
    let f = Fixture::new();
    let mut r = f.rules();
    r["coordinator_models"] = json!([{"engine":"codex-acp","model":"fixture-model",
        "tiers":{"standard":{"min":"low","max":"high"}}}]);
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        code(f.load().unwrap().coordinator()),
        "portable_coordinator_unavailable"
    );
    r["coordinator_models"][0]["tiers"]["standard"] = json!({"min":"high","max":"high"});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        f.load().unwrap().coordinator().unwrap().model(),
        "fixture-model"
    );
}

#[test]
fn consultant_uses_consultation_list_and_falls_back_to_design() {
    let f = Fixture::new();
    let mut rules = f.parity();
    for engine in ["codex-acp", "claude-agent-acp"] {
        for p in rules["models"][engine]["policy"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            p["preferred_for"] = json!(["testing"]);
        }
    }
    // Nothing lists `consultation`: the consultant keeps using the design list.
    rules["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["design"]);
    f.write("config/cortex/routing.json", &rules);
    let fallback = f
        .load()
        .unwrap()
        .choose(
            "worker-senior-consultant",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(fallback.model(), "sol");
    assert_eq!(fallback.decision["work_kind_policy"]["work_kind"], "design");

    // Once a model lists `consultation`, only that model is eligible and design is ignored.
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] =
        json!(["consultation"]);
    f.write("config/cortex/routing.json", &rules);
    let listed = f
        .load()
        .unwrap()
        .choose(
            "worker-senior-consultant",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(listed.model(), "sonnet");
    assert_eq!(
        listed.decision["work_kind_policy"]["work_kind"],
        "consultation"
    );
    assert_eq!(listed.decision["work_kind_policy"]["mode"], "listed_only");

    // A consultation model placed only at the flagship tier still qualifies: the
    // owner named it for the consultant, so its tier never excludes it.
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!(["testing"]);
    let flagship = rules["models"]["codex-acp"]["tiers"]
        .as_object()
        .and_then(|t| t.keys().next().cloned())
        .unwrap();
    rules["models"]["codex-acp"]["tiers"][&flagship] = json!(["flagship"]);
    rules["models"]["codex-acp"]["policy"][&flagship]["preferred_for"] = json!(["consultation"]);
    f.write("config/cortex/routing.json", &rules);
    let frontier = f
        .load()
        .unwrap()
        .choose(
            "worker-senior-consultant",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(frontier.model(), flagship);
    assert_eq!(
        frontier.decision["work_kind_policy"]["work_kind"],
        "consultation"
    );

    // An architect keeps the design list.
    let architect = f
        .load()
        .unwrap()
        .choose(
            "worker-architect",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(
        architect.decision["work_kind_policy"]["work_kind"],
        "design"
    );
}

#[test]
fn automatic_effort_follows_complexity_in_every_model_tier() {
    let (f, mut rules) = profile_fixture();
    let range = json!({"min":"low","max":"high"});
    rules["pin"] = json!({"backend-dev":"codex-acp/sol"});
    for (tier, sprint_complexities) in [
        ("light", &["low", "normal"][..]),
        ("standard", &["low", "normal"][..]),
        ("deep", &["low", "normal", "high"][..]),
        ("flagship", &["high"][..]),
    ] {
        rules["coordinator_models"] = json!([
            {"engine":"codex-acp","model":"sol","tiers":{(tier):range}}
        ]);
        rules["models"]["codex-acp"]["tiers"]["sol"] = json!([tier]);
        rules["models"]["codex-acp"]["policy"]["sol"]["tier_efforts"] = json!({(tier):range});
        f.write("config/cortex/routing.json", &rules);
        let resolver = f.load().unwrap();
        for (complexity, expected) in [("low", "low"), ("normal", "medium"), ("high", "high")] {
            // A sprint task targets Light, Standard or Deep. The sole model is
            // placed at `tier`, so its capability is the tier's points plus the
            // effort's rank; the lowest effort that covers the target is used,
            // and a model that cannot cover it leaves the owner's default.
            let points = match tier {
                "light" => 0,
                "standard" => 2,
                "deep" => 4,
                _ => 6,
            };
            let (target, required) = match complexity {
                "low" => ("light", 0),
                "normal" => ("standard", 3),
                _ => ("deep", 6),
            };
            let lowest = ["low", "medium", "high"]
                .iter()
                .enumerate()
                .find(|(rank, _)| points + *rank as u32 >= required)
                .map(|(_, e)| *e);
            let sprint = resolver.sprint_route(complexity).unwrap();
            match lowest {
                Some(effort) => {
                    let sprint = sprint.unwrap();
                    assert_eq!(sprint["tier"], target, "sprint {complexity} on {tier}");
                    assert_eq!(sprint["effort"], effort, "sprint on {tier}");
                }
                // A pool that cannot cover the complexity keeps the member automatic
                // (decided again at dispatch) instead of a weaker default.
                None => assert_eq!(
                    sprint,
                    Some(json!({"unmet":true,"complexity":complexity})),
                    "sprint {complexity} on {tier}"
                ),
            }
            let _ = sprint_complexities;
            let worker = resolver
                .choose(
                    "worker-backend-dev",
                    &json!({"complexity":complexity}),
                    &Default::default(),
                    tier == "flagship",
                    None,
                )
                .unwrap();
            assert_eq!(worker.model(), "sol");
            assert_eq!(worker.decision["tier"], tier);
            assert_eq!(
                worker.parameters["thought_level"], expected,
                "worker on {tier}"
            );
        }
    }
}

#[test]
fn standard_work_on_a_light_only_model_obeys_its_light_range() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["providers"] = json!(["codex-acp"]);
    rules["models"]["codex-acp"]["auto"] = json!(["luna"]);
    rules["models"]["codex-acp"]["policy"]["luna"] = json!({
        "also_standard_for":["implementation"],"effort_ladder":["high","xhigh","max"],
        "tier_efforts":{"light":{"min":"low","max":"medium"}}
    });
    f.write("config/cortex/routing.json", &rules);
    let route = f
        .load()
        .unwrap()
        .choose(
            "worker-backend-dev",
            &json!({"complexity":"normal"}),
            &Default::default(),
            true,
            None,
        )
        .unwrap();
    assert_eq!(route.model(), "luna");
    assert_eq!(route.parameters["thought_level"], "medium");
}

// ------------------------------------------------- Model availability

fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
/// Minutes after the host's local midnight, the same zone the windows use.
fn local_minutes(epoch: f64) -> i64 {
    let seconds = epoch as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    assert!(!unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null());
    i64::from(parts.tm_hour * 60 + parts.tm_min)
}
fn clock_text(minute: i64) -> String {
    let minute = minute.rem_euclid(1440);
    format!("{:02}:{:02}", minute / 60, minute % 60)
}
/// A window `[now + from, now + to)` in local time around `epoch`.
fn window_around(epoch: f64, from: i64, to: i64) -> Value {
    let now = local_minutes(epoch);
    json!({"start":clock_text(now + from),"end":clock_text(now + to)})
}
fn write_availability(f: &Fixture, rules: Value) {
    f.write(
        "config/cortex/model-availability.json",
        &json!({"rules":rules}),
    );
}
fn worker_engine(f: &Fixture, epoch: f64) -> Result<String, CoreError> {
    f.load()
        .unwrap()
        .with_clock(epoch)
        .choose(
            "worker-planner",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .map(|r| r.engine().to_owned())
}

#[test]
fn a_route_outside_its_working_window_is_not_chosen_and_one_inside_is() {
    let f = Fixture::new();
    f.parity();
    let epoch = epoch_now();
    let baseline = worker_engine(&f, epoch).unwrap();
    // The window of the engine that would win is closed for the next hour: the
    // other engine takes the work, and the menu stops offering the closed one.
    write_availability(
        &f,
        json!([{"scope":"provider","target":baseline,
        "window":window_around(epoch, 60, 120)}]),
    );
    let moved = worker_engine(&f, epoch).unwrap();
    assert_ne!(moved, baseline);
    // Inside its window the same provider is chosen as before.
    write_availability(
        &f,
        json!([{"scope":"provider","target":baseline,
        "window":window_around(epoch, -60, 60)}]),
    );
    assert_eq!(worker_engine(&f, epoch).unwrap(), baseline);
    // A window crossing midnight is judged on the local clock.
    write_availability(
        &f,
        json!([{"scope":"provider","target":baseline,
        "window":window_around(epoch, 1, 1439)}]),
    );
    assert_ne!(worker_engine(&f, epoch).unwrap(), baseline);
    // A model's own window applies when its provider sets none.
    let model = if baseline == "codex-acp" {
        "codex-acp/sol"
    } else {
        "claude-agent-acp/sonnet"
    };
    write_availability(
        &f,
        json!([{"scope":"model","target":model,
        "window":window_around(epoch, 60, 120)}]),
    );
    let model_moved = worker_engine(&f, epoch).unwrap();
    assert_ne!(model_moved, baseline);
    // A provider window outranks the model's.
    write_availability(
        &f,
        json!([
            {"scope":"model","target":model,"window":window_around(epoch, 60, 120)},
            {"scope":"provider","target":baseline,"window":window_around(epoch, -60, 60)},
        ]),
    );
    assert_eq!(worker_engine(&f, epoch).unwrap(), baseline);
    // Every route closed: nothing is selected (no substitute outside any window).
    write_availability(
        &f,
        json!([
            {"scope":"provider","target":"codex-acp","window":window_around(epoch, 60, 120)},
            {"scope":"provider","target":"claude-agent-acp","window":window_around(epoch, 60, 120)},
        ]),
    );
    assert!(worker_engine(&f, epoch).is_err());
}

#[test]
fn a_pinned_route_outside_its_window_is_refused_not_replaced() {
    let f = Fixture::new();
    let mut rules = f.parity();
    rules["pin"]["planner"] = json!("claude-agent-acp/sonnet");
    f.write("config/cortex/routing.json", &rules);
    let epoch = epoch_now();
    assert_eq!(worker_engine(&f, epoch).unwrap(), "claude-agent-acp");
    write_availability(
        &f,
        json!([{"scope":"provider","target":"claude-agent-acp",
        "window":window_around(epoch, 60, 120)}]),
    );
    assert_eq!(code(worker_engine(&f, epoch)), "pinned_route_unavailable");
}

/// The Claude plan (`cn_claude`) with `used` percent of its weekly limit, resetting
/// in two days.
fn claude_week(f: &Fixture, used: f64) {
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(f.base.join("state/cortex/quota"))
        .unwrap();
    f.write(
        "state/cortex/quota/cn_claude.json",
        &json!({"seven_day":{"used":used,"resets_at":epoch_now() + 2.0 * 86_400.0,"source":"event"}}),
    );
}

#[test]
fn unlimited_routes_take_the_work_only_when_the_plan_cannot_carry_it() {
    let f = Fixture::new();
    f.parity();
    let epoch = epoch_now();
    // Without any rule the plan-limited Claude route wins this work.
    claude_week(&f, 5.0);
    assert_eq!(worker_engine(&f, epoch).unwrap(), "claude-agent-acp");
    write_availability(
        &f,
        json!([{"scope":"provider","target":"codex-acp","unlimited":true}]),
    );
    // 5% used with two days left: the plan covers the work, so it goes first.
    assert_eq!(worker_engine(&f, epoch).unwrap(), "claude-agent-acp");
    // 90% used with two days left: 10% cannot carry a day at the default share
    // (about 14%), so the unlimited route takes over.
    claude_week(&f, 90.0);
    assert_eq!(worker_engine(&f, epoch).unwrap(), "codex-acp");
    // The decision says why.
    let route = f
        .load()
        .unwrap()
        .with_clock(epoch)
        .choose(
            "worker-planner",
            &json!({}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(route.decision["decided_by"], "plan_pace");
    // Marking the tight plan's own provider unlimited too leaves nothing to ration.
    write_availability(
        &f,
        json!([
            {"scope":"provider","target":"codex-acp","unlimited":true},
            {"scope":"provider","target":"claude-agent-acp","unlimited":true},
        ]),
    );
    assert_eq!(worker_engine(&f, epoch).unwrap(), "claude-agent-acp");
}

#[test]
fn an_observed_heavy_pace_makes_a_comfortable_looking_plan_tight() {
    let f = Fixture::new();
    f.parity();
    let epoch = epoch_now();
    write_availability(
        &f,
        json!([{"scope":"provider","target":"codex-acp","unlimited":true}]),
    );
    // 40% used, two days left: 60% remains, which the default 14% a day covers.
    claude_week(&f, 40.0);
    assert_eq!(worker_engine(&f, epoch).unwrap(), "claude-agent-acp");
    // The journal shows the plan has been consuming 35% a day for three days, so
    // the remaining 60% lasts less than two more days: prefer the unlimited route.
    let reset = epoch + 2.0 * 86_400.0;
    let sample = |days_ago: f64, used: f64| {
        let at = epoch - days_ago * 86_400.0;
        json!({"k":"s","t":at,"s":at - 1.0,"c":"cn_claude","w":"seven_day","u":used,"r":reset})
    };
    let journal = [
        sample(3.0, 0.0),
        sample(2.0, 35.0),
        sample(1.0, 70.0),
        sample(0.0, 100.0),
    ];
    let text: Vec<String> = journal.iter().map(Value::to_string).collect();
    std::fs::write(
        f.base.join("state/cortex/routing-cost.jsonl"),
        text.join("\n"),
    )
    .unwrap();
    assert_eq!(worker_engine(&f, epoch).unwrap(), "codex-acp");
}

// ---------------------------------------------------------------- Adaptive Auto

/// A calibrated observed-cost journal: for each run `(connection, engine, model,
/// effort, tokens per prompt, window points per prompt)`, ten single-model
/// intervals over about two days, so every run meets the calibration gates.
fn write_costs(f: &Fixture, runs: &[(&str, &str, &str, &str, u64, f64)]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let resets = now + 4.0 * 86_400.0;
    let start = now - 3.0 * 86_400.0;
    let step = 2.5 * 86_400.0 / (10 * runs.len()) as f64;
    let mut lines = Vec::new();
    let mut used = std::collections::BTreeMap::new();
    for (connection, ..) in runs {
        if used.insert(*connection, 10.0_f64).is_none() {
            lines.push(json!({"k":"s","t":start,"s":start,"c":connection,"w":"secondary","u":10.0,"r":resets}));
        }
    }
    // The runs alternate round by round, so every interval holds one prompt of
    // one model and each model's intervals span the whole period.
    let mut slot = 0.0;
    for _ in 0..10 {
        for (connection, engine, model, effort, tokens, points) in runs {
            slot += 1.0;
            let at = start + slot * step;
            let total = used.get_mut(connection).unwrap();
            *total += points;
            lines.push(json!({"k":"p","t":at - 1.0,"c":connection,"e":engine,"m":model,"f":effort,"n":tokens}));
            lines.push(
                json!({"k":"s","t":at,"s":at,"c":connection,"w":"secondary","u":*total,"r":resets}),
            );
        }
    }
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(f.base.join("state/cortex/routing-cost.jsonl"), text).unwrap();
}

/// The preset's shape: cheap models placed in deep high-xhigh, standard
/// medium-high and light medium; flagship models in flagship low-xhigh.
fn auto_fixture(models: &[(&str, &str, bool)]) -> Fixture {
    let (f, mut rules) = profile_fixture();
    rules["coordinator_models"] = json!(models
        .iter()
        .map(|(engine, model, flagship)| if *flagship {
            json!({"engine":engine,"model":model,"tiers":{"flagship":{"min":"low","max":"xhigh"}}})
        } else {
            json!({"engine":engine,"model":model,"tiers":{
                "deep":{"min":"high","max":"xhigh"},
                "standard":{"min":"medium","max":"high"},
                "light":{"min":"medium","max":"medium"}}})
        })
        .collect::<Vec<_>>());
    f.write("config/cortex/routing.json", &rules);
    f
}

fn classified(scores: [u8; 7], confidence: f64) -> Value {
    json!({"intent":"implementation","confidence":confidence,"reason_codes":[],"origin":"llm",
        "scores":{"reasoning":scores[0],"scope":scores[1],"uncertainty":scores[2],
            "coordination":scores[3],"architectural_impact":scores[4],
            "regression_risk":scores[5],"verification":scores[6]}})
}

/// The pin Auto resolves, as `(model, effort, guard, cost basis, pin)`.
fn auto_choice(
    f: &Fixture,
    classification: &Value,
    strategy: &str,
    adaptive: bool,
) -> (String, String, String, String, Value) {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let pin = provider
        .auto_coordinator_pin(
            &f.base.join("project"),
            classification,
            strategy,
            adaptive,
            "auto",
        )
        .unwrap()
        .unwrap();
    let model = pin["resolution"]["selection"]["model"]
        .as_str()
        .unwrap()
        .to_owned();
    let connection = if matches!(model.as_str(), "sonnet" | "opus") {
        "cn_claude"
    } else {
        "cn_fixture"
    };
    assert_eq!(pin["route_id"], json!(route_of(f, connection, &model)));
    (
        model,
        pin["parameters"]["thought_level"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        pin["resolution"]["selection"]["guard"]
            .as_str()
            .unwrap()
            .to_owned(),
        pin["resolution"]["selection"]["cost_basis"]
            .as_str()
            .unwrap()
            .to_owned(),
        pin,
    )
}

#[test]
fn auto_picks_the_cheapest_sufficient_pair_for_each_difficulty_at_cold_start() {
    let f = auto_fixture(&[
        ("codex-acp", "sol", false),
        ("claude-agent-acp", "sonnet", false),
        ("codex-acp", "astra", true),
        ("claude-agent-acp", "opus", true),
    ]);
    let pick = |s: [u8; 7], c: f64, strategy: &str| {
        let (m, e, g, basis, _) = auto_choice(&f, &classified(s, c), strategy, true);
        (m, e, g, basis)
    };
    // Trivial and ordinary work never reach a flagship pair.
    let light = pick([0, 0, 0, 0, 0, 0, 0], 0.9, "balanced");
    assert_eq!((light.0.as_str(), light.1.as_str()), ("sol", "medium"));
    assert_eq!(light.3, "prior");
    let standard = pick([2, 2, 1, 1, 1, 1, 1], 0.9, "balanced");
    assert_eq!(
        (standard.0.as_str(), standard.1.as_str()),
        ("sol", "medium")
    );
    // Deep work: the cheaper model at its high effort, not a flagship at low.
    let deep = pick([3, 2, 2, 2, 2, 2, 2], 0.9, "balanced");
    assert_eq!(
        (deep.0.as_str(), deep.1.as_str(), deep.2.as_str()),
        ("sol", "high", "excluded")
    );
    // The same work under Quality needs capability 7: Sol xhigh equals Astra
    // medium, and the cheaper tier wins the tie.
    let quality = pick([3, 2, 2, 2, 2, 2, 2], 0.9, "quality");
    assert_eq!((quality.0.as_str(), quality.1.as_str()), ("sol", "xhigh"));
    // Frontier work (capability 8) is the one case only a flagship covers.
    let frontier = pick([4, 4, 3, 4, 4, 3, 3], 0.95, "balanced");
    assert_eq!(
        (
            frontier.0.as_str(),
            frontier.1.as_str(),
            frontier.2.as_str()
        ),
        ("astra", "high", "needs_flagship")
    );
    // A low-confidence classification never buys a flagship: capped at Deep.
    let unsure = pick([4, 4, 3, 4, 4, 3, 3], 0.4, "balanced");
    assert_eq!((unsure.0.as_str(), unsure.1.as_str()), ("sol", "high"));
}

#[test]
fn auto_with_a_failed_classification_uses_the_safe_target_not_the_default_coordinator() {
    let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
    let failed = json!({"intent":"other","confidence":0.0,"reason_codes":["classifier_timeout"],
        "origin":"fallback","scores":{"reasoning":0,"scope":0,"uncertainty":0,"coordination":0,
        "architectural_impact":0,"regression_risk":0,"verification":0}});
    // Escalation can recover: Standard at medium.
    let (model, effort, _, _, pin) = auto_choice(&f, &failed, "balanced", true);
    assert_eq!((model.as_str(), effort.as_str()), ("sol", "medium"));
    assert_eq!(pin["resolution"]["classification"]["origin"], "fallback");
    assert_eq!(pin["resolution"]["difficulty"]["tier"], "standard");
    // It cannot: Deep at high.
    let (model, effort, _, _, pin) = auto_choice(&f, &failed, "balanced", false);
    assert_eq!((model.as_str(), effort.as_str()), ("sol", "high"));
    assert_eq!(pin["resolution"]["difficulty"]["tier"], "deep");
}

#[test]
fn auto_uses_observed_limit_consumption_to_prefer_the_cheaper_sufficient_pair() {
    let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
    f.used("cn_fixture", 30.0);
    let deep = classified([3, 2, 2, 2, 2, 2, 2], 0.9);
    // Cold start, Quality (capability 7): the prior picks Sol xhigh.
    let (model, effort, _, basis, _) = auto_choice(&f, &deep, "quality", true);
    assert_eq!(
        (model.as_str(), effort.as_str(), basis.as_str()),
        ("sol", "xhigh", "prior")
    );
    // Observed: Sol xhigh burns 40% more of the limit than Astra medium.
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "sol", "xhigh", 14_000, 1.4),
            ("cn_fixture", "codex-acp", "astra", "medium", 10_000, 1.0),
        ],
    );
    let (model, effort, guard, basis, pin) = auto_choice(&f, &deep, "quality", true);
    assert_eq!(
        (
            model.as_str(),
            effort.as_str(),
            guard.as_str(),
            basis.as_str()
        ),
        ("astra", "medium", "economy", "observed")
    );
    assert_eq!(pin["resolution"]["selection"]["sufficient"], true);
    // Fast never takes the economy branch, even with the same evidence.
    let (model, _, _, _, _) = auto_choice(&f, &deep, "fast", true);
    assert_eq!(model, "sol");
    // Observed the other way round: the cheaper model keeps the work.
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "sol", "xhigh", 8_000, 0.8),
            ("cn_fixture", "codex-acp", "astra", "medium", 13_000, 1.3),
        ],
    );
    let (model, effort, guard, basis, _) = auto_choice(&f, &deep, "quality", true);
    assert_eq!(
        (
            model.as_str(),
            effort.as_str(),
            guard.as_str(),
            basis.as_str()
        ),
        ("sol", "xhigh", "excluded", "observed")
    );
    // A busy flagship window (85%) keeps the economy branch closed.
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "sol", "xhigh", 14_000, 1.4),
            ("cn_fixture", "codex-acp", "astra", "medium", 10_000, 1.0),
        ],
    );
    f.used("cn_fixture", 85.0);
    let (model, _, _, _, _) = auto_choice(&f, &deep, "quality", true);
    assert_eq!(model, "sol");
}

/// Review finding 3, through the product path. The observed-cost journal is fed by
/// the real quota refresh (parser, cache merge, journal) and the prompts, and the
/// automatic coordinator choice reads the calibration from that file. A poll that
/// observed no weekly window (a credit-only read, an unreadable retained sibling)
/// is not a sample, so a Sol and an Astra prompt in one genuine interval never
/// become two attributable intervals; separate single-model intervals still
/// calibrate and change the choice, with or without such polls between them.
#[test]
fn auto_calibration_ignores_polls_that_observed_no_weekly_window() {
    use workspace_service::config_read_model::usage_refresh::{refresh, Refresh};
    const CONNECTION: &str = "cn_0123456789ab";
    let deep = classified([3, 2, 2, 2, 2, 2, 2], 0.9);
    let now = clock();
    let start = now - 3.0 * 86_400.0;
    let hour = 3_600.0;
    // (model, effort, tokens per prompt, window points per prompt)
    let sol = ("sol", "xhigh", 14_000_u64, 2_u64);
    let astra = ("astra", "medium", 10_000_u64, 1_u64);
    let rig = |f: &Fixture| {
        let state = f.base.join("state");
        let prompt = {
            let state = state.clone();
            move |at: f64, run: (&str, &str, u64, u64)| {
                std::fs::create_dir_all(state.join("cortex")).unwrap();
                let line = json!({"k":"p","t":at,"c":CONNECTION,"e":"codex-acp","m":run.0,"f":run.1,"n":run.2});
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(state.join("cortex/routing-cost.jsonl"))
                    .unwrap();
                use std::io::Write;
                writeln!(file, "{line}").unwrap();
            }
        };
        let poll = move |at: f64, limits: Value| {
            let mut bucket = json!({"limitId":"codex"});
            for (key, value) in limits.as_object().unwrap() {
                bucket[key.as_str()] = value.clone();
            }
            let response = json!({"id":2,"result":{"rateLimits":bucket}});
            let outcome = refresh(&state, CONNECTION, at, || parse_codex(&response, at)).unwrap();
            assert_eq!(outcome, Refresh::Checked { ok: true }, "{response}");
        };
        (prompt, poll)
    };
    let credit_only = || json!({"credits":cli_unlimited()});
    let weekly = |used: u64| json!({"secondary":cli_window(used)});

    // A Sol and an Astra prompt in every genuine interval, a credit-only poll between
    // them. Nothing is attributable: the choice stays on the cold-start prior.
    let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
    f.used("cn_fixture", 30.0);
    let (prompt, poll) = rig(&f);
    let mut used = 10;
    for round in 0..18 {
        let t = start + round as f64 * 3.0 * hour;
        poll(t, weekly(used));
        let (first, second) = if round % 2 == 0 {
            (sol, astra)
        } else {
            (astra, sol)
        };
        prompt(t + 600.0, first);
        poll(t + 1200.0, credit_only());
        prompt(t + 1800.0, second);
        used += second.3;
    }
    poll(start + 18.0 * 3.0 * hour, weekly(used));
    let (model, effort, _, basis, _) = auto_choice(&f, &deep, "quality", true);
    assert_eq!(
        (model.as_str(), effort.as_str(), basis.as_str()),
        ("sol", "xhigh", "prior"),
        "a credit-only poll is no weekly sample"
    );

    // Single-model intervals alternate between the two; credit-only polls between a
    // prompt and the next genuine observation change nothing: the evidence is calibrated
    // and Sol xhigh burns twice the limit of Astra medium.
    for noise in [false, true] {
        let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
        f.used("cn_fixture", 30.0);
        let (prompt, poll) = rig(&f);
        let mut used = 10;
        poll(start, weekly(used));
        for i in 0..18 {
            let t = start + i as f64 * 3.0 * hour;
            let run = if i % 2 == 0 { sol } else { astra };
            prompt(t + hour, run);
            if noise {
                poll(t + 2.0 * hour, credit_only());
            }
            used += run.3;
            poll(t + 3.0 * hour, weekly(used));
        }
        let (model, effort, guard, basis, _) = auto_choice(&f, &deep, "quality", true);
        assert_eq!(
            (
                model.as_str(),
                effort.as_str(),
                guard.as_str(),
                basis.as_str()
            ),
            ("astra", "medium", "economy", "observed"),
            "noise {noise}"
        );
    }
}

/// Review finding 2, through the product path with an injected clock. A delayed
/// authenticated response crosses an Astra completion that finishes while the request
/// is in flight, and the provider's snapshot is either at the end of the request (it
/// holds the Astra point) or at its start (it does not). The producer's request-start
/// stamp misattributes the first ordering to Sol and a receipt-only stamp misattributes
/// the second: each makes Sol look costlier than it is and turns the automatic choice
/// to Astra by economy. The producer now keeps the whole request span, so neither
/// ordering is attributed and the choice stays on the observed, genuinely cheaper Sol.
#[test]
fn auto_calibration_never_attributes_a_delayed_response_across_two_models() {
    use std::cell::Cell;
    use workspace_service::config_read_model::usage_refresh::{refresh, refresh_observed, Refresh};
    #[derive(Clone, Copy, Debug)]
    enum Producer {
        /// The current producer: the span from the request to the receipt.
        Span,
        /// The earlier producer: the time the request was sent.
        RequestStart,
        /// A receipt-only stamp.
        Receipt,
    }
    const CONNECTION: &str = "cn_0123456789ab";
    let deep = classified([3, 2, 2, 2, 2, 2, 2], 0.9);
    let hour = 3_600.0;
    let latency = 5.0;
    // (model, effort, tokens per prompt, window points per prompt): Sol and Astra
    // each burn one point per prompt, so Sol is genuinely not worth replacing.
    let sol = ("sol", "xhigh", 14_000_u64, 1_u64);
    let astra = ("astra", "medium", 10_000_u64, 1_u64);
    let choice = |producer: Producer, snapshot_at_end: bool| -> (String, String, String) {
        let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
        f.used("cn_fixture", 30.0);
        let state = f.base.join("state");
        std::fs::create_dir_all(state.join("cortex")).unwrap();
        let prompt = |at: f64, run: (&str, &str, u64, u64)| {
            let line = json!({"k":"p","t":at,"c":CONNECTION,"e":"codex-acp","m":run.0,"f":run.1,"n":run.2});
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(state.join("cortex/routing-cost.jsonl"))
                .unwrap();
            use std::io::Write;
            writeln!(file, "{line}").unwrap();
        };
        // One authenticated poll scheduled at `started`, answered `latency` later by
        // the injected clock; `in_flight` is a prompt that finishes during the request.
        let poll = |started: f64, used: u64, in_flight: Option<(f64, (&str, &str, u64, u64))>| {
            let clock = Cell::new(started);
            let response = json!({"id":2,"result":{"rateLimits":{"limitId":"codex",
                "secondary":cli_window(used),"credits":cli_unlimited()}}});
            let read = || {
                if let Some((at, run)) = in_flight {
                    prompt(at, run);
                }
                clock.set(started + latency);
                parse_codex(&response, started)
            };
            let outcome = match producer {
                Producer::Span => {
                    refresh_observed(&state, CONNECTION, started, || clock.get(), read)
                }
                Producer::RequestStart => refresh(&state, CONNECTION, started, read),
                Producer::Receipt => refresh(&state, CONNECTION, started + latency, read),
            }
            .unwrap();
            assert_eq!(outcome, Refresh::Checked { ok: true }, "{producer:?}");
        };
        let start = clock() - 5.0 * 86_400.0;
        let mut used = 10;
        poll(start, used, None);
        // Genuine single-model intervals, alternating, clear of every request.
        for i in 0..18 {
            let t = start + i as f64 * 3.0 * hour;
            let run = if i % 2 == 0 { sol } else { astra };
            prompt(t + hour, run);
            used += run.3;
            poll(t + 2.0 * hour, used, None);
        }
        // Delayed responses that cross an Astra completion; Sol finishes before or
        // after the request according to where the provider's snapshot is.
        for j in 0..12 {
            let t = start + (18.0 * 3.0 + j as f64 * 4.0) * hour;
            let in_flight = Some((t + 2.0 * hour + 2.0, astra));
            if snapshot_at_end {
                prompt(t + hour, sol);
                used += 2;
                poll(t + 2.0 * hour, used, in_flight);
                poll(t + 3.0 * hour, used, None);
            } else {
                poll(t + 2.0 * hour, used, in_flight);
                prompt(t + 2.0 * hour + 300.0, sol);
                used += 2;
                poll(t + 3.0 * hour, used, None);
            }
        }
        let (model, effort, _, basis, _) = auto_choice(&f, &deep, "quality", true);
        (model, effort, basis)
    };
    let cheaper_sol = ("sol".to_owned(), "xhigh".to_owned(), "observed".to_owned());
    let economy_astra = (
        "astra".to_owned(),
        "medium".to_owned(),
        "observed".to_owned(),
    );
    // The span keeps neither ordering.
    for snapshot_at_end in [true, false] {
        assert_eq!(
            choice(Producer::Span, snapshot_at_end),
            cheaper_sol,
            "span, snapshot_at_end={snapshot_at_end}"
        );
    }
    // Each point stamp misattributes the ordering it cannot see.
    assert_eq!(choice(Producer::RequestStart, true), economy_astra);
    assert_eq!(choice(Producer::Receipt, false), economy_astra);
    // ... and happens to be right for the other one (they are not a fix).
    assert_eq!(choice(Producer::RequestStart, false), cheaper_sol);
    assert_eq!(choice(Producer::Receipt, true), cheaper_sol);
}

#[test]
fn an_auto_task_keeps_its_manual_route_as_the_fallback_and_the_mode_does_not_change_it() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = auto_fixture(&[("codex-acp", "sol", false), ("codex-acp", "astra", true)]);
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let sol = route_of(&f, "cn_fixture", "sol");
    let settings = json!({"model":sol,"effort":"high","mode":"auto","language":"en",
        "coordinator":{"mode":"auto","strategy":"balanced","adaptiveEscalation":true}});
    // The manual route of the same settings object is unchanged by the extra key.
    let manual = provider.task_route(&root, &settings).unwrap();
    assert_eq!(manual.model, "sol");
    assert_eq!(manual.parameters["thought_level"], "high");
}

/// The runtime's decision on a coordinator escalation of the resolution an Auto pin recorded.
fn escalate(f: &Fixture, resolution: &Value, kind: &str, tier: Option<&str>, prior: u64) -> Value {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    provider
        .coordinator_escalation(
            &f.base.join("project"),
            &json!({"resolution":resolution,"kind":kind,"target_tier":tier,"evidence":1,
                "prior_changes":prior,"requested_by":"coordinator","trigger":null}),
        )
        .unwrap()
}

#[test]
fn an_escalation_raises_the_recorded_route_one_cheapest_sufficient_step_at_a_time() {
    let f = auto_fixture(&[
        ("codex-acp", "sol", false),
        ("claude-agent-acp", "sonnet", false),
        ("codex-acp", "astra", true),
        ("claude-agent-acp", "opus", true),
    ]);
    let deep = classified([3, 2, 2, 2, 2, 2, 2], 0.9);
    let (model, effort, _, _, pin) = auto_choice(&f, &deep, "balanced", true);
    assert_eq!((model.as_str(), effort.as_str()), ("sol", "high"));
    let first = escalate(&f, &pin["resolution"], "effort", None, 0);
    assert_eq!(first["accepted"], true, "{first}");
    assert_eq!(first["kind"], "effort");
    assert_eq!(first["to"]["model"], "sol");
    assert_eq!(first["to"]["effort"], "xhigh");
    assert_eq!(first["pin"]["parameters"]["thought_level"], "xhigh");
    assert_eq!(first["capability"]["from"], 6);
    assert_eq!(first["capability"]["to"], 7);
    let resolution = &first["pin"]["resolution"];
    assert_eq!(resolution["source"], "escalation");
    assert_eq!(resolution["escalation"]["n"], 1);
    assert_eq!(resolution["escalation"]["requested_by"], "coordinator");
    assert_eq!(resolution["difficulty"]["tier"], "deep");
    // The model's own ceiling is reached: effort cannot go higher.
    let ceiling = escalate(&f, resolution, "effort", None, 1);
    assert_eq!(
        (ceiling["accepted"].clone(), ceiling["code"].clone()),
        (json!(false), json!("already_at_ceiling"))
    );
    // A flagship tier is reached only on request, and only a flagship covers it.
    let tier = escalate(&f, resolution, "tier", Some("flagship"), 1);
    assert_eq!(tier["accepted"], true, "{tier}");
    assert_eq!(tier["to"]["model"], "astra");
    assert_eq!(tier["to"]["effort"], "high");
    assert_eq!(
        tier["pin"]["resolution"]["selection"]["guard"],
        "needs_flagship"
    );
    // The task's route changes are bounded.
    let third = escalate(&f, &tier["pin"]["resolution"], "model", None, 2);
    assert_eq!(third["code"], "limit_reached");
    // A task with no resolution (a manual task) is never escalated.
    let manual = escalate(&f, &Value::Null, "effort", None, 0);
    assert_eq!(manual["code"], "owner_pinned_route");
}

#[test]
fn an_availability_fallback_keeps_the_requirement_and_an_exhausted_provider_is_never_a_target() {
    let f = auto_fixture(&[
        ("codex-acp", "sol", false),
        ("claude-agent-acp", "sonnet", false),
        ("codex-acp", "astra", true),
    ]);
    let deep = classified([3, 2, 2, 2, 2, 2, 2], 0.9);
    let (model, effort, _, _, pin) = auto_choice(&f, &deep, "balanced", true);
    assert_eq!((model.as_str(), effort.as_str()), ("sol", "high"));
    let resolution = pin["resolution"].clone();
    // Sol still runs: nothing moves for availability.
    let same = escalate(&f, &resolution, "availability", None, 0);
    assert_eq!(
        (same["accepted"].clone(), same["code"].clone()),
        (json!(false), json!("route_available"))
    );
    // The Codex plan is used up (no credits): the whole provider leaves the pool.
    f.used("cn_fixture", 100.0);
    let moved = escalate(&f, &resolution, "availability", None, 0);
    assert_eq!(moved["accepted"], true, "{moved}");
    assert_eq!(moved["kind"], "availability");
    assert_eq!(moved["to"]["model"], "sonnet");
    assert_eq!(moved["to"]["effort"], "high");
    let kept = &moved["pin"]["resolution"];
    assert_eq!(kept["source"], "availability");
    assert_eq!(
        kept["difficulty"]["required_capability"],
        resolution["difficulty"]["required_capability"]
    );
    assert_eq!(kept["difficulty"]["tier"], "deep");
    // An availability move is not a capability-raising change.
    assert_eq!(kept["escalation"]["n"], 0);
    // Frontier work while the only flagship's provider is exhausted: the strongest pair
    // left is chosen and recorded as not sufficient, and no flagship is invented.
    let (model, _, _, _, flagship) = auto_choice(
        &f,
        &classified([4, 4, 3, 4, 4, 3, 3], 0.95),
        "balanced",
        true,
    );
    assert_eq!(model, "sonnet");
    assert_eq!(flagship["resolution"]["selection"]["sufficient"], false);
    // The pair below the requirement is recorded (with the classification) but it
    // covers nothing: no consumer may start a task on it.
    assert_eq!(flagship["resolution"]["selection"]["covers"], false);
    // A request above that route names the quota as the reason.
    let above = escalate(&f, &flagship["resolution"], "tier", Some("flagship"), 0);
    assert_eq!(above["code"], "quota_exhausted_for_target", "{above}");
}

#[test]
fn automatic_worker_routing_prefers_the_cheaper_observed_candidate_only_when_all_are_observed() {
    let (f, rules) = profile_fixture();
    let _ = rules;
    let node = json!({"complexity":"normal"});
    let choose = || {
        f.load()
            .unwrap()
            .choose(
                "worker-backend-dev",
                &node,
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    let cold = choose();
    assert_eq!(cold.decision["cost_basis"], "prior");
    assert_eq!(cold.decision["rank_version"], 16);
    let tier = cold.decision["tier"].as_str().unwrap().to_owned();
    // Partial observation: nothing changes.
    write_costs(
        &f,
        &[("cn_fixture", "codex-acp", "sol", "high", 10_000, 1.0)],
    );
    assert_eq!(choose().model(), cold.model());
    assert_eq!(choose().decision["cost_basis"], "prior");
    // Every candidate of the tier observed: the cheapest wins, whichever way it falls.
    let candidates = [
        ("cn_claude", "claude-agent-acp", "sonnet", "high"),
        ("cn_fixture", "codex-acp", "sol", "high"),
        ("cn_fixture", "codex-acp", "legacy", "medium"),
    ];
    for cheapest in ["sol", "legacy", "sonnet"] {
        // Owner preferences keep precedence over cost: the work kind's engine
        // affinity ranks before any cost comparison, so a cheaper model on the
        // other engine does not displace it.
        let affinity_wins = cheapest == "sonnet";
        let runs: Vec<_> = candidates
            .iter()
            .map(|(c, e, m, effort)| {
                (
                    *c,
                    *e,
                    *m,
                    *effort,
                    10_000,
                    if *m == cheapest { 0.5 } else { 2.0 },
                )
            })
            .collect();
        write_costs(&f, &runs);
        let chosen = choose();
        assert_eq!(chosen.decision["tier"], tier);
        assert_eq!(chosen.decision["cost_basis"], "observed", "{cheapest}");
        if affinity_wins {
            assert_ne!(chosen.model(), "sonnet");
        } else {
            assert_eq!(chosen.model(), cheapest);
        }
        assert_eq!(chosen.decision["selection"]["rule"], "cheapest_sufficient");
    }
}

// ------------------------------------------------------------ Routing history

use workspace_service::native_routes::history::HistoryTable;

/// One routing cell as the store aggregates it: `weight` effective observations of
/// which `ok` were first-pass successes.
fn cell(
    scope: &str,
    task_type: &str,
    engine: &str,
    model: &str,
    effort: &str,
    weight: f64,
    ok: f64,
) -> cortex_core::store::routing_history::Cell {
    cortex_core::store::routing_history::Cell {
        scope: scope.into(),
        task_type: task_type.into(),
        engine: engine.into(),
        model: model.into(),
        effort: effort.into(),
        weight,
        ok,
        rework: 0.0,
        review_fail: 0.0,
        token_sum: 0.0,
        token_weight: 0.0,
        duration_sum: 0.0,
        duration_weight: 0.0,
    }
}

fn with_history(
    f: &Fixture,
    cells: Vec<cortex_core::store::routing_history::Cell>,
) -> RouteResolver {
    f.load()
        .unwrap()
        .with_history(std::sync::Arc::new(HistoryTable::from_cells(cells)))
}

#[test]
fn coordinator_history_demotes_a_pair_that_keeps_needing_rework_but_only_with_evidence() {
    let (f, _) = profile_fixture();
    let cold = f.load().unwrap().sprint_route("high").unwrap().unwrap();
    assert_eq!(
        (cold["model"].as_str(), cold["effort"].as_str()),
        (Some("sonnet"), Some("xhigh"))
    );
    assert!(
        cold["resolution"]["selection"].get("history").is_none(),
        "cold start explains nothing extra"
    );
    // Too few observations: the cold-start choice stands.
    let few = with_history(
        &f,
        vec![cell(
            "coordinator",
            "implementation",
            "claude-agent-acp",
            "sonnet",
            "xhigh",
            7.0,
            0.0,
        )],
    )
    .sprint_route("high")
    .unwrap()
    .unwrap();
    assert_eq!(few["model"], "sonnet");
    // Twelve observations, two first-pass successes: Sonnet xhigh counts one level
    // lower (7 to 6). Deep needs 6 here, so it still serves: a demotion removes a
    // pair only when it was exactly sufficient, and it never buys a flagship.
    let weak = with_history(
        &f,
        vec![cell(
            "coordinator",
            "implementation",
            "claude-agent-acp",
            "sonnet",
            "xhigh",
            12.0,
            2.0,
        )],
    )
    .sprint_route("high")
    .unwrap()
    .unwrap();
    assert_eq!(
        (weak["model"].as_str(), weak["tier"].as_str()),
        (Some("sonnet"), Some("deep")),
        "{weak}"
    );
    assert_eq!(weak["resolution"]["selection"]["required"], 6);
    assert_ne!(weak["resolution"]["selection"]["guard"], "economy");
    // History is per kind of task: the same cell under another intent changes nothing.
    let other = with_history(
        &f,
        vec![cell(
            "coordinator",
            "debugging",
            "claude-agent-acp",
            "sonnet",
            "xhigh",
            12.0,
            2.0,
        )],
    )
    .sprint_route("high")
    .unwrap()
    .unwrap();
    assert_eq!(other["model"], "sonnet");
    // An exhausted provider stays excluded whatever its history says.
    f.used("cn_claude", 100.0);
    let good = with_history(
        &f,
        vec![cell(
            "coordinator",
            "implementation",
            "claude-agent-acp",
            "sonnet",
            "xhigh",
            40.0,
            40.0,
        )],
    )
    .sprint_route("high")
    .unwrap()
    .unwrap();
    assert_eq!(good["model"], "sol");
}

/// The real resolver, with a sufficient pair available: reliable local history may
/// order the pairs that cover the declared complexity, but it never puts a pair
/// below the assessed requirement in service, and the recorded `covers` describes
/// the pair that was actually selected.
#[test]
fn coordinator_history_never_selects_a_pair_below_the_assessed_requirement() {
    let (f, mut rules) = profile_fixture();
    // Sol is placed in Deep at medium..high (capabilities 5 and 6), Sonnet at
    // high..xhigh (6 and 7). High work is Deep at high: it needs capability 6.
    rules["coordinator_models"] = json!([
        {"engine":"codex-acp","model":"sol","tiers":{"deep":{"min":"medium","max":"high"}}},
        {"engine":"claude-agent-acp","model":"sonnet","tiers":{"deep":{"min":"high","max":"xhigh"}}}
    ]);
    f.write("config/cortex/routing.json", &rules);
    let cold = f.load().unwrap().sprint_route("high").unwrap().unwrap();
    assert_eq!(
        (cold["model"].as_str(), cold["effort"].as_str()),
        (Some("sol"), Some("high")),
        "{cold}"
    );
    // Sol medium (capability 5) has succeeded first pass 40 of 40 times on this kind
    // of task: it is one point short of the requirement and history must not use it.
    let proven = |cells| {
        with_history(&f, cells)
            .sprint_route("high")
            .unwrap()
            .unwrap()
    };
    let history = || {
        vec![cell(
            "coordinator",
            "implementation",
            "codex-acp",
            "sol",
            "medium",
            40.0,
            40.0,
        )]
    };
    let route = proven(history());
    let selection = &route["resolution"]["selection"];
    assert_eq!(
        (route["model"].as_str(), route["effort"].as_str()),
        (Some("sol"), Some("high")),
        "{route}"
    );
    assert_eq!(selection["covers"], true, "{route}");
    assert!(selection["capability"].as_u64().unwrap() >= 6, "{route}");
    assert!(
        selection.get("history").is_none_or(|h| h != "promoted"),
        "{route}"
    );
    // With the proven model's provider exhausted the other model serves; its recorded
    // coverage is that of the pair actually selected.
    f.used("cn_fixture", 100.0);
    let other = proven(history());
    assert_eq!(
        (other["model"].as_str(), other["effort"].as_str()),
        (Some("sonnet"), Some("high")),
        "{other}"
    );
    assert_eq!(other["resolution"]["selection"]["covers"], true);
}

#[test]
fn worker_history_orders_candidates_after_hard_preferences_and_never_adds_a_flagship() {
    let (f, _) = profile_fixture();
    let node = json!({"complexity":"normal"});
    let cold = f
        .load()
        .unwrap()
        .choose(
            "worker-backend-dev",
            &node,
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert!(cold.decision.get("history").is_none());
    let kind = cold.decision["affinity"]["work_kind"]
        .as_str()
        .unwrap()
        .to_owned();
    let effort = cold.parameters["thought_level"].to_string();
    let engine = if cold.model() == "sonnet" {
        "claude-agent-acp"
    } else {
        "codex-acp"
    };
    // Too few observations of the cold pick: unchanged.
    let few = with_history(
        &f,
        vec![cell(
            "worker",
            &kind,
            engine,
            cold.model(),
            &effort,
            5.0,
            0.0,
        )],
    )
    .choose(
        "worker-backend-dev",
        &node,
        &Default::default(),
        false,
        None,
    )
    .unwrap();
    assert_eq!(few.model(), cold.model());
    assert!(few.decision.get("history").is_none());
    // The cold pick keeps needing rework for this kind of work. The candidates of
    // the same preference are reordered; the tier stays the owner's.
    let weak = with_history(
        &f,
        vec![cell(
            "worker",
            &kind,
            engine,
            cold.model(),
            &effort,
            14.0,
            3.0,
        )],
    )
    .choose(
        "worker-backend-dev",
        &node,
        &Default::default(),
        false,
        None,
    )
    .unwrap();
    assert_eq!(weak.decision["tier"], cold.decision["tier"]);
    assert_ne!(weak.decision["tier"], "flagship");
    if weak.model() != cold.model() {
        assert_eq!(weak.decision["decided_by"], "history");
        assert_eq!(weak.decision["history"]["applied"], true);
    } else {
        // No other candidate shared the pick's preference: history cannot override it.
        assert!(weak.decision.get("history").is_none());
    }
    // A demotion of every candidate changes nothing: there is no better one.
    let mut every = Vec::new();
    for m in ["sol", "legacy", "sonnet"] {
        let engine = if m == "sonnet" {
            "claude-agent-acp"
        } else {
            "codex-acp"
        };
        for e in ["low", "medium", "high", "xhigh"] {
            every.push(cell("worker", &kind, engine, m, e, 14.0, 3.0));
        }
    }
    let all = with_history(&f, every)
        .choose(
            "worker-backend-dev",
            &node,
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(all.model(), cold.model());
}

// ------------------------------------------- Worker and review model x effort pairs

fn architect(f: &Fixture, complexity: &str) -> workspace_service::native_routes::SelectedRoute {
    f.load()
        .unwrap()
        .choose(
            "worker-architect",
            &json!({"complexity":complexity}),
            &Default::default(),
            true,
            None,
        )
        .unwrap()
}

#[test]
fn a_worker_takes_the_cheaper_sufficient_pair_over_a_flagship_only_when_it_reaches_the_requirement()
{
    // An escalated normal architect targets the flagship tier at medium (capability
    // 7). Sonnet at xhigh in its deep range is also 7; a flagship at low is only 6.
    let (f, _) = profile_fixture();
    let cold = architect(&f, "normal");
    assert_eq!(
        (cold.model(), cold.decision["tier"].as_str()),
        ("opus", Some("flagship"))
    );
    assert_eq!(cold.parameters["thought_level"], "medium");
    assert_eq!(cold.decision["pair_scope"], "tier");
    // Every sufficient effort of the flagship pairs is observed too (medium, high and
    // xhigh); the higher ones are dearer (an effort's cost follows its mean tokens), so
    // the comparison stays on medium.
    let runs = |sonnet: f64, flagship: f64| {
        let medium = (flagship * 10_000.0) as u64;
        [
            (
                "cn_claude",
                "claude-agent-acp",
                "opus",
                "medium",
                medium,
                flagship,
            ),
            ("cn_claude", "claude-agent-acp", "opus", "high", 30_000, 3.0),
            (
                "cn_claude",
                "claude-agent-acp",
                "opus",
                "xhigh",
                40_000,
                4.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "xhigh",
                10_000,
                sonnet,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "deepish",
                "xhigh",
                10_000,
                3.0,
            ),
            (
                "cn_fixture",
                "codex-acp",
                "astra",
                "medium",
                medium,
                flagship,
            ),
            ("cn_fixture", "codex-acp", "astra", "high", 30_000, 3.0),
            ("cn_fixture", "codex-acp", "astra", "xhigh", 40_000, 4.0),
            ("cn_fixture", "codex-acp", "sol", "xhigh", 10_000, 3.0),
        ]
    };
    // Observed: the deep model at xhigh costs half of the flagship at medium.
    write_costs(&f, &runs(0.5, 2.0));
    let cheaper = architect(&f, "normal");
    assert_eq!(
        (cheaper.model(), cheaper.decision["tier"].as_str()),
        ("sonnet", Some("deep"))
    );
    assert_eq!(cheaper.parameters["thought_level"], "xhigh");
    assert_eq!(cheaper.decision["pair_scope"], "cross_tier");
    assert_eq!(cheaper.decision["cost_basis"], "observed");
    assert_eq!(cheaper.decision["selection"]["sufficient"], true);
    assert_eq!(cheaper.decision["selection"]["capability"], 7);
    assert_eq!(cheaper.decision["selection"]["required"], 7);
    // Observed the other way round: the flagship at medium is the cheaper sufficient pair.
    write_costs(&f, &runs(2.0, 0.5));
    let flagship = architect(&f, "normal");
    assert_eq!(
        (flagship.model(), flagship.decision["tier"].as_str()),
        ("opus", Some("flagship"))
    );
    // High-complexity work needs capability 8: the cheap deep model at xhigh (7)
    // is not sufficient however cheap it is, so only a flagship at high serves.
    write_costs(&f, &runs(0.1, 2.0));
    let hard = architect(&f, "high");
    assert_eq!(hard.decision["tier"], "flagship");
    assert_eq!(hard.parameters["thought_level"], "high");
    assert_eq!(hard.decision["selection"]["sufficient"], true);
    assert_eq!(hard.decision["selection"]["required"], 8);
}

#[test]
fn a_reviewer_never_runs_below_its_effort_target_and_a_cheaper_pair_must_be_sufficient() {
    let f = Fixture::new();
    let mut r = f.parity();
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    // Sol is the preferred engine for review but tops out at medium.
    r["engine_affinity"] = json!({"review":"codex-acp"});
    r["models"]["codex-acp"]["policy"]["sol"]["tier_efforts"] = json!({
        "standard":{"min":"low","max":"medium"},"deep":{"min":"low","max":"medium"}});
    f.write("config/cortex/routing.json", &r);
    let review = |node: Value| {
        f.load()
            .unwrap()
            .choose(
                "worker-code-reviewer",
                &node,
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    // A normal review targets medium: Sol serves it on its preferred engine.
    let first = review(json!({"work_kind":"review"}));
    assert_eq!(first.model(), "sol");
    assert_eq!(first.parameters["thought_level"], "medium");
    // A rerun targets high. Sol cannot provide it; Sonnet can, so Sonnet reviews
    // at high instead of Sol reviewing below the target.
    let rerun = review(json!({"work_kind":"review","review_rerun":1}));
    assert_eq!(rerun.model(), "sonnet");
    assert_eq!(rerun.parameters["thought_level"], "high");
    assert_eq!(rerun.decision["selection"]["sufficient"], true);
    assert_eq!(rerun.decision["selection"]["target_effort"], "high");
}

#[test]
fn a_reviewer_compares_sufficient_pairs_across_tiers_on_observed_cost() {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["tiers"]["sol"] = json!("deep");
    r["models"]["claude-agent-acp"]["tiers"]["sonnet"] = json!("standard");
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    r["models"]["codex-acp"]["policy"]["sol"]["tier_efforts"] =
        json!({"deep":{"min":"low","max":"xhigh"}});
    r["models"]["claude-agent-acp"]["policy"]["sonnet"]["tier_efforts"] =
        json!({"standard":{"min":"high","max":"xhigh"}});
    // No engine is preferred: only sufficiency and cost decide.
    r["engine_affinity"] = json!({"review":"none"});
    f.write("config/cortex/routing.json", &r);
    let review = || {
        f.load()
            .unwrap()
            .choose(
                "worker-code-reviewer",
                &json!({"work_kind":"review"}),
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    // Cold start: the owner's tier order, the standard-tier model first.
    let cold = review();
    assert_eq!(
        (cold.model(), cold.decision["tier"].as_str()),
        ("sonnet", Some("standard"))
    );
    assert_eq!(cold.parameters["thought_level"], "high");
    assert_eq!(cold.decision["pair_scope"], "tier");
    // Every sufficient effort of both models is observed (the comparison across tiers
    // needs all of them, not only the cheapest of each): `(medium, high, xhigh)` of Sol
    // in Deep and `(high, xhigh)` of Sonnet in Standard.
    // A model's cost is its consumption per token times an effort's mean tokens, so an
    // effort is cheaper or dearer through its tokens (the share follows the tokens).
    let observed = |sol: (u64, u64, u64), sonnet: (u64, u64)| {
        let row = |c: &'static str, e: &'static str, m: &'static str, ef: &'static str, t: u64| {
            (c, e, m, ef, t, t as f64 / 10_000.0)
        };
        vec![
            row("cn_fixture", "codex-acp", "sol", "medium", sol.0),
            row("cn_fixture", "codex-acp", "sol", "high", sol.1),
            row("cn_fixture", "codex-acp", "sol", "xhigh", sol.2),
            row("cn_claude", "claude-agent-acp", "sonnet", "high", sonnet.0),
            row("cn_claude", "claude-agent-acp", "sonnet", "xhigh", sonnet.1),
        ]
    };
    // Observed: the deep model at medium (capability 5) is cheaper than the
    // standard model at high (4), and both reach the requirement (3).
    write_costs(&f, &observed((5_000, 15_000, 20_000), (10_000, 15_000)));
    let cheaper = review();
    assert_eq!(
        (cheaper.model(), cheaper.decision["tier"].as_str()),
        ("sol", Some("deep"))
    );
    assert_eq!(cheaper.parameters["thought_level"], "medium");
    assert_eq!(cheaper.decision["pair_scope"], "cross_tier");
    write_costs(&f, &observed((20_000, 25_000, 30_000), (10_000, 15_000)));
    let dearer = review();
    assert_eq!(
        (dearer.model(), dearer.decision["tier"].as_str()),
        ("sonnet", Some("standard"))
    );
    // A rerun targets high: Sol at medium is below the target, so however cheap
    // it is, it is not a sufficient pair and the standard model reviews.
    write_costs(&f, &observed((1_000, 30_000, 35_000), (10_000, 15_000)));
    let rerun = f
        .load()
        .unwrap()
        .choose(
            "worker-code-reviewer",
            &json!({"work_kind":"review","review_rerun":1}),
            &Default::default(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(rerun.model(), "sonnet");
    assert_eq!(rerun.parameters["thought_level"], "high");
}

/// The review setup of `a_reviewer_compares_sufficient_pairs_across_tiers_on_observed_cost`
/// with a model that has two sufficient efforts (Sonnet high and xhigh).
fn review_fixture() -> Fixture {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["tiers"]["sol"] = json!("deep");
    r["models"]["claude-agent-acp"]["tiers"]["sonnet"] = json!("standard");
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
    }
    r["models"]["codex-acp"]["policy"]["sol"]["tier_efforts"] =
        json!({"deep":{"min":"low","max":"xhigh"}});
    r["models"]["claude-agent-acp"]["policy"]["sonnet"]["tier_efforts"] =
        json!({"standard":{"min":"high","max":"xhigh"}});
    r["engine_affinity"] = json!({"review":"none"});
    f.write("config/cortex/routing.json", &r);
    f
}

fn review_with(resolver: RouteResolver) -> workspace_service::native_routes::SelectedRoute {
    resolver
        .choose(
            "worker-code-reviewer",
            &json!({"work_kind":"review"}),
            &Default::default(),
            false,
            None,
        )
        .unwrap()
}

#[test]
fn a_reviewer_runs_a_higher_sufficient_effort_when_it_is_observed_cheaper() {
    let f = review_fixture();
    // Cost is a model's consumption per token times the mean tokens of an effort's
    // prompts, so an effort is cheaper or dearer through its tokens.
    let runs = |sol: u64, high: u64, xhigh: u64| {
        [
            (
                "cn_fixture",
                "codex-acp",
                "sol",
                "medium",
                sol,
                sol as f64 / 10_000.0,
            ),
            // Sol's higher efforts are sufficient too, so they are observed (dearer).
            (
                "cn_fixture",
                "codex-acp",
                "sol",
                "high",
                sol * 3 / 2,
                (sol * 3 / 2) as f64 / 10_000.0,
            ),
            (
                "cn_fixture",
                "codex-acp",
                "sol",
                "xhigh",
                sol * 2,
                (sol * 2) as f64 / 10_000.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "high",
                high,
                high as f64 / 10_000.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "xhigh",
                xhigh,
                xhigh as f64 / 10_000.0,
            ),
        ]
    };
    // Cold start and one observed effort only: the lowest sufficient effort stands.
    let cold = review_with(f.load().unwrap());
    assert_eq!(
        (cold.model(), cold.parameters["thought_level"].as_str()),
        ("sonnet", "high")
    );
    // Both Sonnet efforts reach the requirement; xhigh is observed at 40% of the
    // cost of high, so it is the cheaper sufficient pair and Sol (2.0) is dearer still.
    write_costs(&f, &runs(20_000, 10_000, 4_000));
    let cheaper = review_with(f.load().unwrap());
    assert_eq!(
        (
            cheaper.model(),
            cheaper.parameters["thought_level"].as_str()
        ),
        ("sonnet", "xhigh")
    );
    assert_eq!(cheaper.decision["cost_basis"], "observed");
    assert_eq!(cheaper.decision["selection"]["effort"], "xhigh");
    assert_eq!(cheaper.decision["selection"]["sufficient"], true);
    // The higher effort never wins on being higher: dearer, the lowest stays.
    write_costs(&f, &runs(20_000, 10_000, 16_000));
    let dearer = review_with(f.load().unwrap());
    assert_eq!(dearer.parameters["thought_level"], "high");
    // Within the tie band the lowest effort stays.
    write_costs(&f, &runs(20_000, 10_000, 9_500));
    let tie = review_with(f.load().unwrap());
    assert_eq!(tie.parameters["thought_level"], "high");
    // A higher effort whose cost was never observed cannot compete: high stands.
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "sol", "medium", 20_000, 2.0),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "high",
                10_000,
                1.0,
            ),
        ],
    );
    let unobserved = review_with(f.load().unwrap());
    assert_eq!(unobserved.parameters["thought_level"], "high");
    // Sonnet xhigh is sufficient and unobserved: the placements were not compared on
    // cost, so this is the cold-start decision of the first viable tier.
    assert_eq!(unobserved.decision["cost_basis"], "prior");
    assert_eq!(unobserved.decision["pair_scope"], "tier");
}

#[test]
fn a_reviewers_higher_effort_with_a_better_first_pass_rate_is_cheaper_per_success() {
    let f = review_fixture();
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "sol", "medium", 20_000, 2.0),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "high",
                10_000,
                1.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "xhigh",
                12_000,
                1.2,
            ),
        ],
    );
    let plain = review_with(f.load().unwrap());
    assert_eq!(
        plain.parameters["thought_level"], "high",
        "cheaper per prompt without history"
    );
    // High needs rework a third of the time (not enough to demote it), xhigh
    // almost never: per first-pass success xhigh is the cheaper one.
    let table = |n: f64| {
        vec![
            cell(
                "review",
                "review",
                "claude-agent-acp",
                "sonnet",
                "high",
                n,
                n * 0.65,
            ),
            cell(
                "review",
                "review",
                "claude-agent-acp",
                "sonnet",
                "xhigh",
                n,
                n * 0.95,
            ),
        ]
    };
    let proven = review_with(with_history(&f, table(30.0)));
    assert_eq!(
        (proven.model(), proven.parameters["thought_level"].as_str()),
        ("sonnet", "xhigh")
    );
    // Too few observations: history changes nothing.
    let few = review_with(with_history(&f, table(4.0)));
    assert_eq!(few.parameters["thought_level"], "high");
}

#[test]
fn a_worker_runs_a_higher_sufficient_effort_of_a_flagship_when_it_is_observed_cheaper() {
    // An escalated normal architect targets the flagship tier at medium (capability
    // 7); Opus high (8) and xhigh (9) are sufficient too.
    let (f, _) = profile_fixture();
    let runs = |opus_medium: u64, opus_high: u64| {
        [
            (
                "cn_claude",
                "claude-agent-acp",
                "opus",
                "medium",
                opus_medium,
                opus_medium as f64 / 10_000.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "opus",
                "high",
                opus_high,
                opus_high as f64 / 10_000.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "opus",
                "xhigh",
                50_000,
                5.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "sonnet",
                "xhigh",
                10_000,
                1.0,
            ),
            (
                "cn_claude",
                "claude-agent-acp",
                "deepish",
                "xhigh",
                10_000,
                3.0,
            ),
            ("cn_fixture", "codex-acp", "astra", "medium", 30_000, 3.0),
            ("cn_fixture", "codex-acp", "astra", "high", 40_000, 4.0),
            ("cn_fixture", "codex-acp", "astra", "xhigh", 50_000, 5.0),
            ("cn_fixture", "codex-acp", "sol", "xhigh", 10_000, 3.0),
        ]
    };
    // Opus medium is dearer than Sonnet xhigh, but Opus high is the cheapest pair of
    // all: it was cut before the costs were compared when only its lowest effort stood.
    write_costs(&f, &runs(20_000, 4_000));
    let high = architect(&f, "normal");
    assert_eq!(
        (high.model(), high.decision["tier"].as_str()),
        ("opus", Some("flagship"))
    );
    assert_eq!(high.parameters["thought_level"], "high");
    assert_eq!(high.decision["cost_basis"], "observed");
    assert_eq!(high.decision["selection"]["sufficient"], true);
    // Opus high no cheaper: the deep model at xhigh wins as before.
    write_costs(&f, &runs(20_000, 20_000));
    let sonnet = architect(&f, "normal");
    assert_eq!(
        (sonnet.model(), sonnet.parameters["thought_level"].as_str()),
        ("sonnet", "xhigh")
    );
}

#[test]
fn a_credit_covered_worker_route_is_on_par_with_competitors_on_usage() {
    let (f, mut rules) = profile_fixture();
    // No engine is preferred, so the plan usage is the only thing left to compare.
    rules["engine_affinity"] = json!({"*":"none"});
    f.write("config/cortex/routing.json", &rules);
    let covered = json!({"has_credits":true,"unlimited":true,"balance":null});
    let claude_file = f.base.join("state/cortex/quota/cn_claude.json");
    let route = || {
        f.load()
            .unwrap()
            .choose(
                "worker-backend-dev",
                &json!({"complexity":"normal"}),
                &Default::default(),
                false,
                None,
            )
            .unwrap()
    };
    f.used("cn_claude", 10.0);
    f.used_with_credits(10.0, None);
    let baseline = route().engine().to_owned();
    f.used_with_credits(100.0, Some(covered));
    for rival in [Some(20.0), Some(80.0), None] {
        match rival {
            Some(used) => f.used("cn_claude", used),
            None => {
                let _ = std::fs::remove_file(&claude_file);
            }
        }
        let selected = route();
        // The covered plan percentage is not compared: the choice is the one a
        // competitor with any usage gets. With one known usage the comparison is
        // active but trivial (the covered route takes that same usage); with the
        // rival unknown nothing is comparable and it is recorded as not applied.
        assert_eq!(selected.engine(), baseline, "rival {rival:?}");
        let status = if rival.is_some() {
            "active"
        } else {
            "not_applied:credit_covered"
        };
        assert_eq!(
            selected.decision["usage"]["status"], status,
            "rival {rival:?}"
        );
    }
    // Without credits the plan is exhausted and the competitor serves.
    f.used_with_credits(100.0, None);
    f.used("cn_claude", 20.0);
    assert_eq!(route().engine(), "claude-agent-acp");
}

/// A second account of the Claude engine (a copy of `from` with its own id, usage
/// and catalog snapshot), so a decision compares three accounts.
fn add_account_like(f: &Fixture, from: &str, id: &str) {
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(f.base.join(format!("state/cortex/catalog/{id}")))
        .unwrap();
    let read = |path: &str| -> Value {
        serde_json::from_slice(&std::fs::read(f.base.join(path)).unwrap()).unwrap()
    };
    let mut registry = read("config/cortex/connections.json");
    let mut record = registry["connections"][from].clone();
    record["id"] = json!(id);
    Fixture::approve(&mut record);
    registry["connections"][id] = record;
    f.write("config/cortex/connections.json", &registry);
    let mut snapshot = read(&format!("state/cortex/catalog/{from}/cs_fixture.json"));
    for entry in snapshot["entries"].as_array_mut().unwrap() {
        entry["connection_id"] = json!(id);
        entry["route"]["connection_id"] = json!(id);
        entry["route"].as_object_mut().unwrap().remove("id");
        let hash = digest(&serde_json::to_vec(&entry["route"]).unwrap());
        entry["route"]["id"] = json!(format!("xr_{}", &hash[..24]));
    }
    f.write(
        &format!("state/cortex/catalog/{id}/cs_fixture.json"),
        &snapshot,
    );
}

/// Automatic worker and review routing: a credit-covered account takes a neutral
/// usage and never switches the usage comparison of the other accounts off. Account
/// A (60%) and B (10%) are otherwise equal; adding a covered C must not make the
/// hotter A win over B in the configured order.
#[test]
fn a_credit_covered_account_keeps_the_usage_order_of_the_other_worker_and_review_accounts() {
    // Worker routing.
    let (f, mut rules) = profile_fixture();
    rules["engine_affinity"] = json!({"*":"none"});
    f.write("config/cortex/routing.json", &rules);
    three_account_usage_order(&f, "worker-backend-dev", &json!({"complexity":"normal"}));
    // Review routing: Sol and both Sonnet accounts review at the same tier.
    let f = Fixture::new();
    let mut r = f.parity();
    for (engine, model) in [("codex-acp", "sol"), ("claude-agent-acp", "sonnet")] {
        r["models"][engine]["tiers"][model] = json!("standard");
        r["models"][engine]["policy"][model]["preferred_for"] = json!(["review"]);
        r["models"][engine]["policy"][model]["tier_efforts"] =
            json!({"standard":{"min":"high","max":"xhigh"}});
    }
    r["engine_affinity"] = json!({"review":"none"});
    f.write("config/cortex/routing.json", &r);
    three_account_usage_order(&f, "worker-code-reviewer", &json!({"work_kind":"review"}));
}

fn three_account_usage_order(f: &Fixture, role: &str, node: &Value) {
    add_account_like(f, "cn_claude", "cn_claude2");
    let covered = json!({"has_credits":true,"unlimited":true,"balance":null});
    let none = json!({"has_credits":false,"unlimited":false,"balance":"0"});
    {
        let route = || {
            f.load()
                .unwrap()
                .choose(role, node, &Default::default(), false, None)
                .unwrap()
        };
        f.used("cn_claude", 60.0);
        f.used("cn_claude2", 10.0);
        // Control: the plan of C is spent and no credits cover it, so C leaves the pool
        // and the cooler of A and B serves, with the usage comparison on.
        f.used_with_credits(100.0, Some(none.clone()));
        let spent = route();
        assert_eq!(spent.connection(), "cn_claude2", "{role}");
        assert_eq!(spent.decision["usage"]["compared"], true, "{role}");
        // C is covered at 100%: it is on par and never decides against the usage order
        // of the others, so the hotter A does not win over B.
        f.used_with_credits(100.0, Some(covered.clone()));
        let with_covered = route();
        assert_ne!(
            with_covered.connection(),
            "cn_claude",
            "{role}: {}",
            with_covered.decision
        );
        assert_eq!(with_covered.decision["usage"]["compared"], true, "{role}");
        // The same holds with the usage readings of A and B swapped.
        f.used("cn_claude", 10.0);
        f.used("cn_claude2", 60.0);
        assert_ne!(route().connection(), "cn_claude2", "{role}");
        // Unknown control: a route whose usage is unknown still turns the comparison
        // off (unknown is not zero), covered or not.
        let _ = std::fs::remove_file(f.base.join("state/cortex/quota/cn_claude2.json"));
        assert_eq!(route().decision["usage"]["compared"], false, "{role}");
    }
}

/// One eligible model (Sol) and nothing else the code reviewer (a Standard role,
/// medium target, capability 3) can use: every other model is placed in the
/// flagship tier only. Sol's placements are given as `(tier, min, max)`.
fn single_model_fixture(placements: &[(&str, &str, &str)]) -> Fixture {
    let f = Fixture::new();
    let mut r = f.parity();
    for (engine, model) in [
        ("codex-acp", "luna"),
        ("codex-acp", "astra"),
        ("claude-agent-acp", "sonnet"),
        ("claude-agent-acp", "opus"),
    ] {
        r["models"][engine]["tiers"][model] = json!("flagship");
    }
    r["models"]["codex-acp"]["tiers"]["sol"] =
        json!(placements.iter().map(|(t, ..)| *t).collect::<Vec<_>>());
    let mut efforts = json!({});
    for (tier, min, max) in placements {
        efforts[*tier] = json!({"min":min,"max":max});
    }
    r["models"]["codex-acp"]["policy"]["sol"]["tier_efforts"] = efforts;
    r["models"]["codex-acp"]["policy"]["sol"]["preferred_for"] = json!(["review"]);
    r["engine_affinity"] = json!({"review":"none"});
    f.write("config/cortex/routing.json", &r);
    f
}

fn single_review(f: &Fixture, node: Value) -> workspace_service::native_routes::SelectedRoute {
    f.load()
        .unwrap()
        .choose(
            "worker-code-reviewer",
            &node,
            &Default::default(),
            false,
            None,
        )
        .unwrap()
}

/// A generated profile shaped like the preset's output: every automatic policy
/// entry carries the `cortex-backup:` marker (`native_routes::GENERATED_BACKUP`),
/// a flagship `tier_efforts` maximum of `max` with lower maxima on its other
/// tiers, and the flagship placed in the flagship, deep and standard tiers. The
/// preset (`settings_assistant_preset::build`) emits that marker and those
/// ranges for Quality first, but it is crate-private, so this integration test
/// reproduces the shape while `settings_assistant_tests` keeps the compiler side
/// of the handoff covered. Astra is also named for the work kinds this regression
/// queries; Sol stays the non-flagship control.
fn generated_effort_fixture() -> (Fixture, Value) {
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["tiers"]["astra"] = json!(["flagship", "deep", "standard"]);
    let astra = &mut r["models"]["codex-acp"]["policy"]["astra"];
    astra["tier_efforts"] = json!({
        "flagship":{"min":"low","max":"max"},
        "deep":{"min":"low","max":"xhigh"},
        "standard":{"min":"low","max":"xhigh"}
    });
    astra["preferred_for"] = json!([
        "planning",
        "design",
        "consultation",
        "review",
        "implementation_backend",
        "testing"
    ]);
    astra["preferred_when"] = json!("cortex-backup:");
    f.write("config/cortex/routing.json", &r);
    (f, r)
}

#[test]
fn generated_policy_reaches_max_only_for_flagship_planning_design_and_consultation() {
    let (f, rules) = generated_effort_fixture();
    let evidence = Default::default();

    // An escalated review at high complexity plans at `max` (its own rerun target),
    // but the generated marker keeps the flagship review below the tier ceiling.
    let review = f
        .load()
        .unwrap()
        .choose(
            "worker-code-reviewer",
            &json!({"complexity":"high","review_rerun":2}),
            &evidence,
            true,
            None,
        )
        .unwrap();
    assert_eq!(review.decision["selection"]["target_effort"], "max");
    assert_eq!(
        review.parameters["thought_level"], "xhigh",
        "{}",
        review.decision
    );

    // Observed costs that make `max` by far the cheapest sufficient pair would
    // take it for automatic implementation without the marker's work-kind cap.
    write_costs(
        &f,
        &[
            ("cn_fixture", "codex-acp", "astra", "high", 10_000, 1.0),
            ("cn_fixture", "codex-acp", "astra", "xhigh", 10_000, 1.0),
            ("cn_fixture", "codex-acp", "astra", "max", 1_000, 0.1),
        ],
    );
    let implementation = f
        .load()
        .unwrap()
        .choose(
            "worker-backend-dev",
            &json!({"complexity":"high"}),
            &evidence,
            true,
            None,
        )
        .unwrap();
    assert_eq!(implementation.decision["chosen"], "codex-acp/astra");
    assert_eq!(
        implementation.parameters["thought_level"], "high",
        "{}",
        implementation.decision
    );

    // The same priced journal on the generated flagship is enough for the
    // automatic candidate planner (no model hint, pin or explicit effort) to
    // choose `max` for the work kinds Quality first allows it. Escalation is the
    // runtime's automatic second attempt: it moves the role's target to the
    // flagship tier without naming a model or an effort, which is the only way
    // these two non-consultant roles reach that tier here. A planner that
    // stripped `max` from every generated kind, instead of only outside these
    // kinds and the flagship tier, would choose `high` and fail these assertions.
    for (role, node, escalated) in [
        (
            "worker-planner",
            json!({"work_kind":"planning","complexity":"high"}),
            true,
        ),
        (
            "worker-ux-designer",
            json!({"work_kind":"design","complexity":"high"}),
            true,
        ),
        (
            "worker-senior-consultant",
            json!({"work_kind":"consultation","complexity":"high"}),
            false,
        ),
    ] {
        let selected = f
            .load()
            .unwrap()
            .choose(role, &node, &evidence, escalated, None)
            .unwrap();
        let case = format!("{role} {node}: {}", selected.decision);
        assert_eq!(selected.decision["chosen"], "codex-acp/astra", "{case}");
        assert_eq!(selected.decision["tier"], "flagship", "{case}");
        // The automatic rank path, not a pin, owner request or explicit effort.
        assert_eq!(selected.decision["basis"], "rank", "{case}");
        assert_eq!(selected.decision["model_hint"], "auto", "{case}");
        assert_eq!(selected.decision["model_hint_status"], "auto", "{case}");
        assert_eq!(selected.decision["decided_by"], "only_candidate", "{case}");
        assert_eq!(
            selected.decision["work_kind_policy"]["mode"], "listed_only",
            "{case}"
        );
        assert!(
            selected.decision.get("user_model_request").is_none(),
            "{case}"
        );
        assert_eq!(
            selected.decision["selection"]["rule"], "cheapest_sufficient",
            "{case}"
        );
        // The automatic candidate planner itself planned the flagship at `max`
        // before the final resolution ran; a cap applied only there (rather than
        // in every generated decision) would show `high` here.
        let candidates = selected.decision["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{case}");
        assert_eq!(candidates[0]["route"], "codex-acp/astra", "{case}");
        assert_eq!(candidates[0]["tier"], "flagship", "{case}");
        assert_eq!(candidates[0]["effort"], "max", "{case}");
        // `max` is the observed-cost winner above the planned target, not the
        // target itself: an unpriced or capped choice would run at `high`.
        assert_eq!(
            selected.decision["selection"]["target_effort"], "high",
            "{case}"
        );
        assert_eq!(selected.decision["selection"]["effort"], "max", "{case}");
        assert_eq!(selected.parameters["thought_level"], "max", "{case}");
        assert_eq!(selected.decision["selection"]["sufficient"], true, "{case}");
    }

    // The same observed costs on the same flagship without the generated marker
    // reach `max`, so the cap (not an unpriced journal) explains the choice above.
    let mut uncapped_rules = rules.clone();
    uncapped_rules["models"]["codex-acp"]["policy"]["astra"]["preferred_when"] = json!(null);
    f.write("config/cortex/routing.json", &uncapped_rules);
    let uncapped = f
        .load()
        .unwrap()
        .choose(
            "worker-backend-dev",
            &json!({"complexity":"high"}),
            &evidence,
            true,
            None,
        )
        .unwrap();
    assert_eq!(uncapped.decision["chosen"], "codex-acp/astra");
    assert_eq!(
        uncapped.parameters["thought_level"], "max",
        "{}",
        uncapped.decision
    );

    // An explicit request for the supported `max` is honoured for planning, design
    // and consultation on the generated flagship tier, and refused for every other
    // kind even though the same route offers it.
    let mut pinned = rules.clone();
    pinned["pin"] = json!({
        "worker-planner":"codex-acp/astra:max",
        "worker-ux-designer":"codex-acp/astra:max",
        "worker-senior-consultant":"codex-acp/astra:max",
        "worker-code-reviewer":"codex-acp/astra:max",
        "worker-backend-dev":"codex-acp/astra:max",
        "worker-qa-engineer":"codex-acp/astra:max"
    });
    f.write("config/cortex/routing.json", &pinned);
    for (role, expected) in [
        ("worker-planner", Some("max")),
        ("worker-ux-designer", Some("max")),
        ("worker-senior-consultant", Some("max")),
        ("worker-code-reviewer", None),
        ("worker-backend-dev", None),
        ("worker-qa-engineer", None),
    ] {
        let outcome =
            f.load()
                .unwrap()
                .choose(role, &json!({"complexity":"high"}), &evidence, true, None);
        match expected {
            Some(effort) => {
                let selected = outcome.unwrap();
                assert_eq!(
                    selected.parameters["thought_level"], effort,
                    "{role}: {}",
                    selected.decision
                );
            }
            None => assert_eq!(code(outcome), "pinned_effort_unavailable", "{role}"),
        }
    }

    // The same cap refuses an owner-requested (not pinned) `max` through the
    // normal effort decline: the request names the route and effort, and the
    // generated review may not use it.
    let (f, _) = generated_effort_fixture();
    let store = f.task("Use codex-acp/astra:max for review.");
    let requested = f.load().unwrap().choose(
        "worker-code-reviewer",
        &json!({"model":"codex-acp/astra"}),
        &f.evidence(&store),
        false,
        None,
    );
    assert_eq!(code(requested), "user_requested_effort_unavailable");

    // A hand-written profile without the marker is not restricted: the same
    // pinned `max` review runs at `max`.
    let f = Fixture::new();
    let mut r = f.parity();
    r["models"]["codex-acp"]["tiers"]["astra"] = json!(["flagship", "deep", "standard"]);
    let astra = &mut r["models"]["codex-acp"]["policy"]["astra"];
    astra["tier_efforts"] = json!({"flagship":{"min":"low","max":"max"}});
    astra["preferred_for"] = json!(["review"]);
    r["pin"] = json!({"worker-code-reviewer":"codex-acp/astra:max"});
    f.write("config/cortex/routing.json", &r);
    let manual = f
        .load()
        .unwrap()
        .choose(
            "worker-code-reviewer",
            &json!({"complexity":"high"}),
            &evidence,
            true,
            None,
        )
        .unwrap();
    assert_eq!(manual.decision["chosen"], "codex-acp/astra");
    assert_eq!(manual.parameters["thought_level"], "max");

    // A generated model outside the flagship tier stays capped even when its own
    // range were to name `max`.
    let f = Fixture::new();
    let mut r = f.parity();
    let sol = &mut r["models"]["codex-acp"]["policy"]["sol"];
    sol["tier_efforts"] = json!({
        "deep":{"min":"low","max":"max"},
        "standard":{"min":"low","max":"xhigh"}
    });
    sol["preferred_for"] = json!(["implementation_backend"]);
    sol["preferred_when"] = json!("cortex-backup:implementation=codex-acp/astra");
    r["pin"] = json!({"worker-backend-dev":"codex-acp/sol:max"});
    f.write("config/cortex/routing.json", &r);
    assert_eq!(
        code(f.load().unwrap().choose(
            "worker-backend-dev",
            &json!({"complexity":"high"}),
            &evidence,
            true,
            None,
        )),
        "pinned_effort_unavailable"
    );
}

#[test]
fn a_lower_tier_pair_without_calibrated_cost_runs_its_lowest_sufficient_effort() {
    // Sol is placed in Light only, medium to xhigh. A Standard role at medium asks
    // capability 3: Light medium (1) and high (2) fall short, xhigh (3) reaches it.
    let f = single_model_fixture(&[("light", "medium", "xhigh")]);
    let node = || json!({"work_kind":"review"});
    let cold = single_review(&f, node());
    assert_eq!(
        (cold.model(), cold.decision["tier"].as_str()),
        ("sol", Some("light"))
    );
    assert_eq!(
        cold.parameters["thought_level"], "xhigh",
        "{}",
        cold.decision
    );
    assert_eq!(cold.decision["selection"]["sufficient"], true);
    assert_eq!(cold.decision["selection"]["capability"], 3);
    assert_eq!(cold.decision["selection"]["required"], 3);
    assert_eq!(cold.decision["cost_basis"], "prior");
    // An observed cost of an insufficient effort cannot compare anything either.
    write_costs(
        &f,
        &[("cn_fixture", "codex-acp", "sol", "medium", 10_000, 1.0)],
    );
    let observed = single_review(&f, node());
    assert_eq!(observed.parameters["thought_level"], "xhigh");
    assert_eq!(observed.decision["selection"]["sufficient"], true);
    // Two sufficient efforts, the lowest one unpriced: the lowest sufficient stands.
    let f = single_model_fixture(&[("light", "medium", "max")]);
    write_costs(&f, &[("cn_fixture", "codex-acp", "sol", "max", 1_000, 0.1)]);
    let lowest = single_review(&f, node());
    assert_eq!(lowest.parameters["thought_level"], "xhigh");
}

/// The guarantees of the pair choice on one model placed in Standard (medium only)
/// and Deep (high only), over cold, partly priced and fully priced journals:
/// the pair is always sufficient; unless every sufficient pair is priced the
/// owner's first viable tier (lowest sufficient) runs; with every pair priced the
/// cheaper one runs, whichever tier it is in.
#[test]
fn one_route_across_tiers_follows_the_filter_then_rank_rule() {
    let tokens = |t: u64| t as f64 / 10_000.0;
    // (medium tokens, high tokens, expected tier, expected effort, expected scope)
    let cases: [(Option<u64>, Option<u64>, &str, &str, &str); 6] = [
        (None, None, "standard", "medium", "tier"),
        (Some(10_000), None, "standard", "medium", "tier"),
        (None, Some(10_000), "standard", "medium", "tier"),
        (Some(10_000), Some(4_000), "deep", "high", "cross_tier"),
        (Some(4_000), Some(10_000), "standard", "medium", "tier"),
        // Within the tie band the owner's first tier stays.
        (Some(10_000), Some(9_500), "standard", "medium", "tier"),
    ];
    for (medium, high, tier, effort, scope) in cases {
        let f = single_model_fixture(&[("standard", "medium", "medium"), ("deep", "high", "high")]);
        let mut runs = Vec::new();
        if let Some(t) = medium {
            runs.push(("cn_fixture", "codex-acp", "sol", "medium", t, tokens(t)));
        }
        if let Some(t) = high {
            runs.push(("cn_fixture", "codex-acp", "sol", "high", t, tokens(t)));
        }
        if !runs.is_empty() {
            write_costs(&f, &runs);
        }
        let got = single_review(&f, json!({"work_kind":"review"}));
        let case = format!("medium {medium:?} high {high:?}: {}", got.decision);
        assert_eq!(got.model(), "sol", "{case}");
        assert_eq!(got.decision["tier"], tier, "{case}");
        assert_eq!(got.parameters["thought_level"], effort, "{case}");
        assert_eq!(got.decision["pair_scope"], scope, "{case}");
        assert_eq!(got.decision["selection"]["sufficient"], true, "{case}");
    }
    // A rerun targets high: Standard (medium only) is below it however cheap, so
    // only Deep high is a sufficient pair, priced or not.
    for priced in [false, true] {
        let f = single_model_fixture(&[("standard", "medium", "medium"), ("deep", "high", "high")]);
        if priced {
            write_costs(
                &f,
                &[
                    ("cn_fixture", "codex-acp", "sol", "medium", 1_000, 0.1),
                    ("cn_fixture", "codex-acp", "sol", "high", 10_000, 1.0),
                ],
            );
        }
        let rerun = single_review(&f, json!({"work_kind":"review","review_rerun":1}));
        assert_eq!(rerun.decision["tier"], "deep", "priced {priced}");
        assert_eq!(rerun.parameters["thought_level"], "high", "priced {priced}");
        assert_eq!(
            rerun.decision["selection"]["sufficient"], true,
            "priced {priced}"
        );
    }
}

/// Cross-tier comparison needs every sufficient pair priced, not only the winner of
/// each placement: Standard allows medium and high (both sufficient) while Deep
/// allows xhigh only. A priced Standard medium among an unpriced Standard high was
/// never compared with it, so a cheaper calibrated Deep xhigh cannot take over
/// until the missing observation exists; then the cheapest pair wins.
#[test]
fn a_priced_winner_among_unpriced_efforts_is_not_a_fully_observed_placement() {
    let tokens = |t: u64| t as f64 / 10_000.0;
    // (standard medium, standard high, deep xhigh tokens, tier, effort, scope)
    let cases: [(Option<u64>, Option<u64>, Option<u64>, &str, &str, &str); 5] = [
        // Standard high was never observed: the first viable tier at its lowest effort.
        (
            Some(10_000),
            None,
            Some(4_000),
            "standard",
            "medium",
            "tier",
        ),
        // Every sufficient pair observed and Deep xhigh the cheapest.
        (
            Some(10_000),
            Some(12_000),
            Some(4_000),
            "deep",
            "xhigh",
            "cross_tier",
        ),
        // Every pair observed and Standard high the cheapest.
        (
            Some(10_000),
            Some(3_000),
            Some(4_000),
            "standard",
            "high",
            "tier",
        ),
        // Every pair observed, Standard medium the cheapest.
        (
            Some(3_000),
            Some(12_000),
            Some(4_000),
            "standard",
            "medium",
            "tier",
        ),
        // Deep xhigh unobserved: nothing to compare across tiers.
        (Some(10_000), Some(3_000), None, "standard", "high", "tier"),
    ];
    for (medium, high, xhigh, tier, effort, scope) in cases {
        let f = single_model_fixture(&[("standard", "medium", "high"), ("deep", "xhigh", "xhigh")]);
        let mut runs = Vec::new();
        for (name, observed) in [("medium", medium), ("high", high), ("xhigh", xhigh)] {
            if let Some(t) = observed {
                runs.push(("cn_fixture", "codex-acp", "sol", name, t, tokens(t)));
            }
        }
        write_costs(&f, &runs);
        let got = single_review(&f, json!({"work_kind":"review"}));
        let case = format!("{medium:?} {high:?} {xhigh:?}: {}", got.decision);
        assert_eq!(got.decision["tier"], tier, "{case}");
        assert_eq!(got.parameters["thought_level"], effort, "{case}");
        assert_eq!(got.decision["pair_scope"], scope, "{case}");
        assert_eq!(got.decision["selection"]["sufficient"], true, "{case}");
    }
}

// ------------------------------------------------ Guarantees of the one selection rule

/// xorshift64*: a deterministic generator, so a failing case reproduces from its seed.
struct Gen(u64);

impl Gen {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const EFFORT_NAMES: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The capability scale (`auto_policy`): a tier's points plus the effort's rank.
const TIER_POINTS: [(&str, u32); 3] = [("light", 0), ("standard", 2), ("deep", 4)];
const EFFORT_RANK: [u32; 5] = [0, 1, 2, 3, 3];

/// Worker and reviewer routing over generated owner placements (one model in one
/// to three tiers with overlapping effort ranges) and generated observed costs:
/// the chosen pair is always one the owner permits; it is sufficient whenever any
/// permitted pair is (and the plan says so exactly then); and with no observed
/// cost it is the lowest sufficient effort of its tier, never a lower one that
/// falls short.
#[test]
fn worker_routing_keeps_the_rule_over_generated_placements_and_costs() {
    // The code reviewer is a Standard role at medium effort: capability 3.
    const REQUIRED: u32 = 3;
    for seed in 0..140u64 {
        let mut g = Gen::new(seed);
        let mut free = vec!["light", "standard", "deep"];
        let mut placements: Vec<(&str, usize, usize)> = Vec::new();
        for _ in 0..1 + g.below(3) {
            let tier = free.remove(g.below(free.len()));
            let lo = 1 + g.below(4);
            let hi = lo + g.below(5 - lo);
            placements.push((tier, lo, hi));
        }
        let owned: Vec<(&str, &str, &str)> = placements
            .iter()
            .map(|(t, lo, hi)| (*t, EFFORT_NAMES[*lo], EFFORT_NAMES[*hi]))
            .collect();
        let f = single_model_fixture(&owned);
        let mut sufficient: Vec<(&str, usize)> = Vec::new();
        for (tier, lo, hi) in &placements {
            let points = TIER_POINTS.iter().find(|(t, _)| t == tier).unwrap().1;
            for e in *lo..=*hi {
                if points + EFFORT_RANK[e] >= REQUIRED {
                    sufficient.push((*tier, e));
                }
            }
        }
        let mut runs = Vec::new();
        for e in 1..5 {
            if g.chance(40) {
                let tokens = 1_000 + g.below(9) as u64 * 1_000;
                runs.push((
                    "cn_fixture",
                    "codex-acp",
                    "sol",
                    EFFORT_NAMES[e],
                    tokens,
                    tokens as f64 / 10_000.0,
                ));
            }
        }
        if !runs.is_empty() {
            write_costs(&f, &runs);
        }
        let ctx = format!("seed {seed} placements {placements:?} costs {runs:?}");
        let got = f
            .load()
            .unwrap()
            .choose(
                "worker-code-reviewer",
                &json!({"work_kind":"review"}),
                &Default::default(),
                false,
                None,
            )
            .unwrap_or_else(|e| panic!("{ctx}: refused {}", e.code()));
        let tier = got.decision["tier"].as_str().unwrap();
        let effort = got.parameters["thought_level"].as_str();
        let e = EFFORT_NAMES.iter().position(|n| *n == effort).unwrap();
        // Owner restrictions: the pair is inside a range the owner gave that tier.
        assert!(
            placements
                .iter()
                .any(|(t, lo, hi)| *t == tier && (*lo..=*hi).contains(&e)),
            "{ctx}: chose {tier}/{effort} outside every placement"
        );
        assert_eq!(
            got.decision["selection"]["sufficient"],
            !sufficient.is_empty(),
            "{ctx}"
        );
        if sufficient.is_empty() {
            continue;
        }
        assert!(
            sufficient.contains(&(tier, e)),
            "{ctx}: chose the insufficient {tier}/{effort}"
        );
        assert!(
            got.decision["selection"]["capability"].as_u64().unwrap() >= u64::from(REQUIRED),
            "{ctx}"
        );
        if runs.is_empty() {
            assert_eq!(got.decision["cost_basis"], "prior", "{ctx}");
            assert!(
                !sufficient.iter().any(|(t, lower)| *t == tier && *lower < e),
                "{ctx}: a lower sufficient effort of {tier} was skipped for {effort}"
            );
        }
    }
}

/// Coordinator Auto over generated provider states (plan usage at each level,
/// purchased credits sufficient, insufficient or unreported, retained availability
/// holds) and generated classifications: a route that is held, or exhausted with
/// no sufficient credits, is never chosen; a route exists whenever one is usable;
/// a flagship pair only under its guard; and Quality never asks for less or lands
/// below what Balanced requires.
#[test]
fn coordinator_auto_keeps_the_rule_over_generated_provider_states() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = auto_fixture(&[
        ("codex-acp", "sol", false),
        ("claude-agent-acp", "sonnet", false),
        ("codex-acp", "astra", true),
        ("claude-agent-acp", "opus", true),
    ]);
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let rollout = f.base.join("credentials/sessions/2026/11/12/rollout.jsonl");
    let claude = f.base.join("state/cortex/quota/cn_claude.json");
    let strategies = ["fast", "balanced", "quality"];
    let (mut routed, mut unrouted) = (0, 0);
    for seed in 0..200u64 {
        let mut g = Gen::new(seed);
        let codex_used = g.chance(75).then(|| [10.0, 50.0, 96.0, 100.0][g.below(4)]);
        let credit_state = g.below(3);
        let credits = match credit_state {
            1 => Some(json!({"has_credits":true,"unlimited":true,"balance":null})),
            2 => Some(json!({"has_credits":false,"unlimited":false,"balance":"0"})),
            _ => None,
        };
        match codex_used {
            Some(used) => f.used_with_credits(used, credits),
            None => {
                let _ = std::fs::remove_file(&rollout);
            }
        }
        let claude_used = g.chance(75).then(|| [5.0, 50.0, 97.0, 100.0][g.below(4)]);
        match claude_used {
            Some(used) => f.used("cn_claude", used),
            None => {
                let _ = std::fs::remove_file(&claude);
            }
        }
        let held = [g.chance(25), g.chance(25)];
        let holds: Vec<Value> = ["cn_fixture", "cn_claude"]
            .iter()
            .zip(held)
            .filter(|(_, h)| *h)
            .map(|(c, _)| {
                json!({"connection_id":c,"engine":"fixture","reason":"provider_outage",
                    "observed_at_ms":0,"expires_at":"2999-01-01T00:00:00+00:00"})
            })
            .collect();
        // Exhausted: the plan is spent and no sufficient credits cover it.
        let usable = |codex: bool| {
            if codex {
                !held[0] && !(codex_used == Some(100.0) && credit_state != 1)
            } else {
                !held[1] && claude_used != Some(100.0)
            }
        };
        let scores = [0, 1, 2, 3, 4].map(|_| g.below(5) as u8);
        let scores = [
            scores[0],
            scores[1],
            scores[2],
            scores[3],
            scores[4],
            g.below(5) as u8,
            g.below(5) as u8,
        ];
        let classification = classified(scores, [0.4, 0.7, 0.95][g.below(3)]);
        let adaptive = g.chance(70);
        let ctx = format!(
            "seed {seed}: codex {codex_used:?} credits {credit_state} claude {claude_used:?} held {held:?} scores {scores:?}"
        );
        let pin = |strategy: &str| {
            provider
                .auto_coordinator_pin_held(
                    &root,
                    &classification,
                    strategy,
                    adaptive,
                    "auto",
                    &holds,
                )
                .unwrap()
        };
        let mut selections = Vec::new();
        for strategy in strategies {
            let Some(pin) = pin(strategy) else {
                assert!(
                    !usable(true) && !usable(false),
                    "{ctx}: no route although one is usable"
                );
                continue;
            };
            let selection = pin["resolution"]["selection"].clone();
            let model = selection["model"].as_str().unwrap();
            let codex = matches!(model, "sol" | "astra");
            assert!(
                usable(codex),
                "{ctx}: {strategy} chose the unusable {model}"
            );
            if matches!(model, "astra" | "opus") {
                let guard = selection["guard"].as_str().unwrap();
                assert!(
                    ["needs_flagship", "economy", "quality"].contains(&guard),
                    "{ctx}: {strategy} chose a flagship under {guard}"
                );
                if strategy == "fast" {
                    assert_eq!(guard, "needs_flagship", "{ctx}");
                }
            }
            if selection["sufficient"] == true {
                assert!(
                    selection["capability"].as_u64() >= selection["required"].as_u64(),
                    "{ctx}"
                );
            }
            selections.push((strategy, selection));
        }
        if selections.is_empty() {
            unrouted += 1;
            continue;
        }
        routed += 1;
        let of = |name: &str| selections.iter().find(|(s, _)| *s == name).map(|(_, v)| v);
        if let (Some(balanced), Some(quality)) = (of("balanced"), of("quality")) {
            assert!(
                quality["required"].as_u64() >= balanced["required"].as_u64(),
                "{ctx}"
            );
            assert!(
                quality["capability"].as_u64() >= balanced["required"].as_u64(),
                "{ctx}"
            );
        }
    }
    assert!(
        routed > 20 && unrouted > 0,
        "the generator covers both: {routed} routed, {unrouted} not"
    );
}

// ---- Credit observation model: diagnosis of the review findings (plan 37) ----
//
// Each test reproduces one finding of the independent review through the real
// parser, cache merge, assessment, menu and automatic routing. They fail on the
// code before the observation model and pass with it.

/// The system clock in epoch seconds: provider observations are judged for freshness
/// against it, so fixtures are placed relative to it.
fn clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
/// `seconds` before now.
fn ago(seconds: f64) -> f64 {
    clock() - seconds
}
/// The exact UTC rollout timestamp of an epoch second.
fn rfc3339(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}
impl Homes {
    /// The cached observation of the connection, as the refresh wrote it.
    fn cached(&self) -> Value {
        std::fs::read(self.f.base.join("state/cortex/quota/cn_fixture.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(json!({}))
    }
}

/// Review finding 1 (P2): a rollout line can only repeat credit flags the session
/// copied from an older observation, so it never overrides what the authenticated
/// read reported for the same scope, whatever the line time.
#[test]
fn a_replayed_rollout_never_overrides_the_authenticated_credit_state() {
    let h = Homes::new();
    // T1 rollout unlimited, T2 authenticated explicit no-credits, T3 rollout replays
    // the T1 flags: the plan stays exhausted.
    h.reset();
    h.one(
        &h.native(),
        &[
            limits_line(
                &rfc3339(ago(300.0)),
                Some("codex"),
                json!({"credits":unlimited()}),
            ),
            limits_line(
                &rfc3339(ago(30.0)),
                Some("codex"),
                json!({"credits":unlimited()}),
            ),
        ],
    );
    h.cli_read(
        ago(100.0),
        json!({"primary":cli_window(100),"credits":cli_none()}),
    )
    .unwrap();
    assert!(
        !h.usable(),
        "T1 unlimited, T2 authenticated none, T3 replay: {}",
        h.describe()
    );
    // The inverse: T2 authenticated unlimited, T3 rollout copied no-credit: covered.
    h.reset();
    h.one(
        &h.native(),
        &[
            limits_line(
                &rfc3339(ago(300.0)),
                Some("codex"),
                json!({"credits":no_credits()}),
            ),
            limits_line(
                &rfc3339(ago(30.0)),
                Some("codex"),
                json!({"credits":no_credits()}),
            ),
        ],
    );
    h.cli_read(
        ago(100.0),
        json!({"primary":cli_window(100),"credits":cli_unlimited()}),
    )
    .unwrap();
    assert!(
        h.usable(),
        "T2 authenticated unlimited, T3 copied none: {}",
        h.describe()
    );
}

/// Review finding 2 (P2): an authenticated response without a recognizable
/// rate-limit snapshot never removes a cached live window.
#[test]
fn an_unrecognized_bucket_never_removes_a_cached_live_window() {
    let h = Homes::new();
    for bucket in [json!({}), json!({"unexpected":1}), json!({"windows":[]})] {
        h.reset();
        h.cli_read(ago(100.0), json!({"primary":cli_window(100)}))
            .unwrap();
        assert!(
            !h.usable(),
            "{bucket}: seeded 100% excludes Codex: {}",
            h.describe()
        );
        let _ = h.cli_read(ago(10.0), bucket.clone());
        assert_eq!(
            h.cached()["primary"]["used"],
            100.0,
            "{bucket}: {}",
            h.cached()
        );
        assert!(
            !h.usable(),
            "{bucket}: the live 100% window stays: {}",
            h.describe()
        );
    }
}

/// One selection pass observes a connection once. The menu row takes eligibility,
/// band, usage and credit state from that one provider snapshot, and every model of
/// the account is ranked on it. A reader answering successive reads with different
/// snapshots shows a second read: a row would then say `available` and `covered`
/// next to a `none` credit state, or the opposite, or two models of one account would
/// disagree.
#[test]
fn a_menu_row_comes_from_one_provider_snapshot() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let h = Homes::new();
    let window = json!({"used":100.0,"resets_at":LIVE});
    let snapshot = |credits: Value| {
        json!({"scope":"codex","primary":window,"credits":credits,
            "scopes":[{"scope":"codex","primary":window,"credits":credits}]})
    };
    let covered = snapshot(json!({"has_credits":true,"unlimited":true}));
    let exhausted = snapshot(json!({"has_credits":false,"unlimited":false}));
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let menu = workspace_service::native_routes::with_quota_snapshots(
        move |connection| {
            if connection != "cn_fixture" {
                return json!({});
            }
            if counter.fetch_add(1, Ordering::SeqCst) % 2 == 0 {
                covered.clone()
            } else {
                exhausted.clone()
            }
        },
        || h.f.load().unwrap().menu(&Default::default()).unwrap(),
    );
    let mut codex_models = std::collections::BTreeSet::new();
    for tier in menu["tiers"].as_object().unwrap().values() {
        for entry in tier
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["engine"] == "codex-acp")
        {
            codex_models.insert(entry["model"].as_str().unwrap().to_owned());
            let quota = &entry["quota"];
            let available = entry["state"] == "available";
            assert_eq!(available, quota["band"] == "covered", "{entry}");
            assert_eq!(available, quota["credits"] == "sufficient", "{entry}");
            assert_eq!(quota["used_percent"], 100.0, "{entry}");
        }
    }
    assert!(codex_models.len() > 1, "the account has several models");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "one observation of the connection for every model of the pass"
    );
}

// ---- Credit evidence: decisions read the cache, the background pass renews it ----
//
// Credit state older than 900 s is unknown and never covers an exhausted plan, and
// only an authenticated read makes it current. These tests run the real selection
// entry points (`RouteResolver::load` and every `ConfiguredRoutes` decision that
// reaches it) with no Settings read anywhere, an injected account behind the real
// `refresh` (probe file, 300 s cadence, per-connection lock, parser, cache merge),
// observations aged on disk to pass time, and a fake clock for the pass floor.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use workspace_service::config_read_model::usage_refresh as cli_usage;
use workspace_service::native_routes::credit_renewal::{self, Renewer};

/// The Codex connection of the renewal fixtures: a real connection id (the refresh
/// accepts `cn_` plus twelve hex digits only).
const RENEWAL_CONN: &str = "cn_0123456789ab";
/// Rename the fixture's Codex connection to [`RENEWAL_CONN`]: registry record,
/// catalogue directory and every route identity of its snapshots.
fn rekey(f: &Fixture) {
    let path = "config/cortex/connections.json";
    let mut registry: Value =
        serde_json::from_slice(&std::fs::read(f.base.join(path)).unwrap()).unwrap();
    let mut record = registry["connections"]["cn_fixture"].take();
    record["id"] = json!(RENEWAL_CONN);
    registry["connections"]
        .as_object_mut()
        .unwrap()
        .remove("cn_fixture");
    registry["connections"][RENEWAL_CONN] = record;
    f.write(path, &registry);
    let old = f.base.join("state/cortex/catalog/cn_fixture");
    let new = f.base.join(format!("state/cortex/catalog/{RENEWAL_CONN}"));
    std::fs::rename(&old, &new).unwrap();
    for file in std::fs::read_dir(&new).unwrap() {
        let file = file.unwrap().path();
        let mut snapshot: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for entry in snapshot["entries"].as_array_mut().unwrap() {
            entry["connection_id"] = json!(RENEWAL_CONN);
            entry["route"]["connection_id"] = json!(RENEWAL_CONN);
            entry["route"].as_object_mut().unwrap().remove("id");
            let id = format!(
                "xr_{}",
                &digest(&serde_json::to_vec(&entry["route"]).unwrap())[..24]
            );
            entry["route"]["id"] = json!(id);
        }
        std::fs::write(&file, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
fn renewal_homes() -> Homes {
    let h = Homes::new();
    rekey(&h.f);
    h
}
/// No authenticated observation of the connection, and no rollout.
fn forget_cli(h: &Homes) {
    h.clear();
    for name in ["", ".cli-probe"] {
        let _ = std::fs::remove_file(
            h.f.base
                .join(format!("state/cortex/quota/{RENEWAL_CONN}{name}.json")),
        );
    }
}

/// The injected authenticated Codex account of the fixture connection: successive
/// reads answer the scripted default-bucket limits (`None`: the read fails; an
/// empty script is a failed read too).
struct Account {
    id: String,
    state: PathBuf,
    script: Mutex<std::collections::VecDeque<Option<Value>>>,
    delay: std::time::Duration,
    /// Reads of every account of the fleet that actually ran the provider call.
    total: Arc<AtomicUsize>,
    reads: AtomicUsize,
    inflight: AtomicUsize,
    /// Reads of the fleet that did not run on the background pass's own thread (a
    /// decision or a projection that read a provider).
    foreign: Arc<AtomicUsize>,
}
impl Account {
    /// One read through the real `refresh` (probe, cadence, per-connection lock).
    fn read(&self, stop: &AtomicBool) {
        if stop.load(SeqCst) {
            return;
        }
        if std::thread::current().name() != Some("credit-renewal") {
            self.foreign.fetch_add(1, SeqCst);
        }
        self.inflight.fetch_add(1, SeqCst);
        let at = clock();
        let _ = cli_usage::refresh(&self.state, &self.id, at, || {
            self.reads.fetch_add(1, SeqCst);
            self.total.fetch_add(1, SeqCst);
            std::thread::sleep(self.delay);
            let limits = self.script.lock().unwrap().pop_front().flatten()?;
            let mut bucket = json!({"limitId":"codex"});
            for (key, value) in limits.as_object()? {
                bucket[key.as_str()] = value.clone();
            }
            parse_codex(&json!({"id":2,"result":{"rateLimits":bucket}}), at)
        });
        self.inflight.fetch_sub(1, SeqCst);
    }
}
/// The injected authenticated accounts of one state root, read in the order given
/// (what the service's pass does with its connections); the renewer's clock is fake
/// and paces the pass floor only.
struct Fleet {
    state: PathBuf,
    accounts: Vec<Account>,
    clock: Mutex<f64>,
    started: AtomicUsize,
    /// Reads of all accounts that ran the provider call.
    reads: Arc<AtomicUsize>,
    foreign: Arc<AtomicUsize>,
}
impl Renewer for Fleet {
    fn now(&self) -> f64 {
        *self.clock.lock().unwrap()
    }
    fn connections(&self) -> Vec<String> {
        self.started.fetch_add(1, SeqCst);
        self.accounts.iter().map(|a| a.id.clone()).collect()
    }
    fn due(&self, id: &str) -> bool {
        !cli_usage::checked_recently(&self.state, id, clock())
    }
    fn read(&self, id: &str, stop: &AtomicBool) {
        if let Some(account) = self.accounts.iter().find(|a| a.id == id) {
            account.read(stop);
        }
    }
}
impl Fleet {
    /// Reads that ran off the background pass's thread.
    fn foreign(&self) -> usize {
        self.foreign.load(SeqCst)
    }
    fn account(&self, id: &str) -> &Account {
        self.accounts.iter().find(|a| a.id == id).unwrap()
    }
    fn advance(&self, seconds: f64) {
        *self.clock.lock().unwrap() += seconds;
    }
    /// An answer for the first account.
    fn push(&self, answer: Option<Value>) {
        self.accounts[0].script.lock().unwrap().push_back(answer);
    }
    /// Passes started (each asks the renewer for its connections once).
    fn passes(&self) -> usize {
        self.started.load(SeqCst)
    }
    /// Wait until `n` passes have started and everything has ended: no pass runs and
    /// no read is in flight.
    fn wait_passes(&self, n: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while self.started.load(SeqCst) < n
            || credit_renewal::running(&self.state)
            || self.accounts.iter().any(|a| a.inflight.load(SeqCst) > 0)
        {
            assert!(std::time::Instant::now() < deadline, "pass {n} never ended");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    /// A moment for a pass that was wrongly started to show itself.
    fn quiet(&self) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}
/// The fleet bound as the renewer of the fixture's state root; unbound on drop.
struct Bound {
    account: Arc<Fleet>,
    state: PathBuf,
}
impl std::ops::Deref for Bound {
    type Target = Fleet;
    fn deref(&self) -> &Fleet {
        &self.account
    }
}
impl Drop for Bound {
    fn drop(&mut self) {
        credit_renewal::unbind(&self.state);
    }
}
/// `(connection id, read delay in ms, scripted answers)` per account, in read order.
fn bind_fleet(f: &Fixture, accounts: Vec<(&str, u64, Vec<Option<Value>>)>) -> Bound {
    let state = f.base.join("state");
    let total = Arc::new(AtomicUsize::new(0));
    let foreign = Arc::new(AtomicUsize::new(0));
    let fleet = Arc::new(Fleet {
        state: state.clone(),
        accounts: accounts
            .into_iter()
            .map(|(id, delay_ms, script)| Account {
                id: id.to_owned(),
                state: state.clone(),
                script: Mutex::new(script.into()),
                delay: std::time::Duration::from_millis(delay_ms),
                total: total.clone(),
                reads: AtomicUsize::new(0),
                inflight: AtomicUsize::new(0),
                foreign: foreign.clone(),
            })
            .collect(),
        clock: Mutex::new(1_000_000.0),
        started: AtomicUsize::new(0),
        reads: total,
        foreign,
    });
    credit_renewal::bind(&state, fleet.clone());
    Bound {
        account: fleet,
        state,
    }
}
fn bind_account(f: &Fixture, delay_ms: u64, script: Vec<Option<Value>>) -> Bound {
    bind_fleet(f, vec![(RENEWAL_CONN, delay_ms, script)])
}
/// One authenticated read of the default bucket at `at`, through the real `refresh`.
fn seed_cli(f: &Fixture, at: f64, limits: Value) {
    seed_cli_of(f, RENEWAL_CONN, at, limits);
}
fn seed_cli_of(f: &Fixture, id: &str, at: f64, limits: Value) {
    let mut bucket = json!({"limitId":"codex"});
    for (key, value) in limits.as_object().unwrap() {
        bucket[key.as_str()] = value.clone();
    }
    let response = json!({"id":2,"result":{"rateLimits":bucket}});
    let outcome =
        cli_usage::refresh(&f.base.join("state"), id, at, || parse_codex(&response, at)).unwrap();
    assert_eq!(outcome, cli_usage::Refresh::Checked { ok: true });
}
/// Let `seconds` pass for everything the refresh recorded: its observations and its probe.
fn age_observations(f: &Fixture, seconds: f64) {
    age_observations_of(f, RENEWAL_CONN, seconds);
}
fn age_observations_of(f: &Fixture, id: &str, seconds: f64) {
    let quota = f.base.join("state/cortex/quota");
    for name in [format!("{id}.json"), format!("{id}.cli-probe.json")] {
        let Ok(bytes) = std::fs::read(quota.join(&name)) else {
            continue;
        };
        let mut value: Value = serde_json::from_slice(&bytes).unwrap();
        if name.ends_with(".cli-probe.json") {
            value["checked_at"] = json!(value["checked_at"].as_f64().unwrap() - seconds);
        } else {
            for (_, window) in value.as_object_mut().unwrap() {
                if let Some(at) = window["observed_at"].as_f64() {
                    window["observed_at"] = json!(at - seconds);
                }
            }
        }
        f.write(&format!("state/cortex/quota/{name}"), &value);
    }
}
/// Seconds since the cached credit state was observed.
fn credit_age(f: &Fixture) -> f64 {
    let cache: Value = serde_json::from_slice(
        &std::fs::read(
            f.base
                .join(format!("state/cortex/quota/{RENEWAL_CONN}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    clock() - cache["credits"]["observed_at"].as_f64().unwrap()
}
fn covered_hundred() -> Value {
    json!({"primary":cli_window(100),"credits":cli_unlimited()})
}
/// A covered 100% plan whose last authenticated read is `seconds` old.
fn seed_covered(h: &Homes, seconds: f64) {
    forget_cli(h);
    seed_cli(&h.f, ago(seconds), covered_hundred());
}

// A routing decision and every projection read the cache as it is: evidence past its
// lifetime is unknown and covers nothing. Only the background pass renews it, on its
// own thread, and no decision waits for it. These tests bind an injected account that
// counts which thread read it (`Fleet::foreign`).

/// Longest a decision or projection may take while a provider read is under way.
const PROMPT: std::time::Duration = std::time::Duration::from_millis(1200);
const SLOW_MS: u64 = 2500;

/// A healthy credit-backed route whose last authenticated read is older than the
/// credit lifetime is excluded by expiry alone, in every decision and projection, and
/// none of them waits for or reads the provider; the background pass the same calls
/// asked for then renews it, and the next decision is covered.
#[test]
fn decisions_and_projections_read_the_cache_and_the_background_pass_renews_it() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let h = local_world();
    let fleet = bind_account(&h.f, SLOW_MS, vec![Some(covered_hundred())]);
    let provider = ConfiguredRoutes {
        environment: h.f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = h.f.base.join("project");
    let began = std::time::Instant::now();
    let (chosen, _) = review_dispatch(&h, &Default::default());
    assert_eq!(
        chosen.as_deref(),
        Some("cn_claude"),
        "expired credits cover nothing"
    );
    assert_ne!(h.menu_entry()["state"], "available");
    assert_ne!(h.menu_entry()["quota"]["credits"], "sufficient");
    h.f.load().unwrap();
    assert!(!provider.listing(&root).is_empty());
    let _ = provider.options(&root, &json!({}));
    assert!(began.elapsed() < PROMPT, "waited {:?}", began.elapsed());
    assert!(credit_age(&h.f) > 900.0, "no decision read the provider");
    fleet.wait_passes(1);
    assert_eq!(
        fleet.foreign(),
        0,
        "only the background pass read the provider"
    );
    assert_eq!(fleet.reads.load(SeqCst), 1);
    assert!(credit_age(&h.f) < 60.0, "renewed in the background");
    assert_eq!(h.menu_entry()["state"], "available");
    assert_eq!(h.menu_entry()["quota"]["credits"], "sufficient");
}

/// Fresh covering credits keep a 100% plan eligible, aged ones do not, with no
/// renewer bound at all (the standalone stdio agent and an embedder): the boundary is
/// the credit lifetime, and the decision, the menu and coordinator Auto agree.
#[test]
fn covering_credits_keep_a_full_plan_eligible_until_they_expire() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let h = renewal_homes();
    for (age, covered) in [(10.0, true), (880.0, true), (1000.0, false)] {
        let f = auto_fixture(&[("codex-acp", "sol", false)]);
        rekey(&f);
        let provider = ConfiguredRoutes {
            environment: f.environment(),
            relay: PathBuf::from("/bin/true"),
        };
        let auto = || {
            provider
                .auto_coordinator_pin(
                    &f.base.join("project"),
                    &classified([1, 1, 1, 1, 1, 1, 1], 0.9),
                    "balanced",
                    true,
                    "auto",
                )
                .unwrap()
                .is_some()
        };
        seed_covered(&h, age);
        seed_cli(&f, ago(age), covered_hundred());
        assert_eq!(h.usable(), covered, "age {age}: {}", h.describe());
        assert_eq!(
            h.menu_entry()["quota"]["credits"] == "sufficient",
            covered,
            "age {age}"
        );
        assert_eq!(auto(), covered, "coordinator Auto, age {age}");
    }
}

/// A covered route is renewed ahead of its expiry by the background pass alone: a
/// route decided on every few minutes stays covered for far longer than the credit
/// lifetime (1600 s over four rounds), and no decision waits for any of it.
#[test]
fn the_background_pass_keeps_covering_credits_current_across_their_lifetime() {
    let h = renewal_homes();
    seed_covered(&h, 10.0);
    let account = bind_account(&h.f, 800, vec![Some(covered_hundred()); 4]);
    for round in 1..=4 {
        // 400 s later: older than the 300 s cadence, younger than the 900 s lifetime.
        age_observations(&h.f, 400.0);
        account.advance(400.0);
        let began = std::time::Instant::now();
        assert!(h.usable(), "round {round}: {}", h.describe());
        assert!(
            began.elapsed() < std::time::Duration::from_millis(600),
            "round {round}: the decision waited {:?}",
            began.elapsed()
        );
        account.wait_passes(round);
        assert_eq!(account.reads.load(SeqCst), round);
        assert!(credit_age(&h.f) < 60.0, "round {round}");
    }
    assert_eq!(account.foreign(), 0);
}

/// Bounded failure: a failed read, a response that omits its credits and one with an
/// explicit null leave expired evidence expired (the route stays excluded, nothing is
/// assumed), and none of them is read again inside the cadence however many
/// decisions follow. The next cadence slot reads again and honours the answer.
#[test]
fn a_failed_or_omitted_renewal_leaves_expired_evidence_excluded_and_is_not_repeated() {
    let h = renewal_homes();
    let answers = [
        ("failed read", None),
        ("credits omitted", Some(json!({"primary":cli_window(100)}))),
        (
            "credits null",
            Some(json!({"primary":cli_window(100),"credits":Value::Null})),
        ),
    ];
    for (name, answer) in answers {
        seed_covered(&h, 1000.0);
        let account = bind_account(&h.f, 0, vec![answer]);
        assert!(!h.usable(), "{name}: {}", h.describe());
        account.wait_passes(1);
        for _ in 0..5 {
            assert!(!h.usable(), "{name}");
        }
        account.quiet();
        assert_eq!(
            account.reads.load(SeqCst),
            1,
            "{name}: no retry inside the cadence"
        );
        // The floor and the cadence pass: the next request reads again.
        account.advance(30.0);
        age_observations(&h.f, 301.0);
        account.push(Some(covered_hundred()));
        h.f.load().unwrap();
        account.wait_passes(2);
        assert!(h.usable(), "{name}: recovered: {}", h.describe());
        assert_eq!(account.reads.load(SeqCst), 2, "{name}");
    }
}

/// Explicit revocation: a renewal that reports no credits withdraws coverage, both
/// when the old evidence was merely due (the decision still uses it, the background
/// read revokes it for the next one) and when it had expired (excluded at once, and
/// the background read records that the provider reports none).
#[test]
fn a_renewal_that_reports_no_credits_revokes_coverage() {
    let h = renewal_homes();
    let none = json!({"primary":cli_window(100),"credits":cli_none()});
    seed_covered(&h, 400.0);
    let account = bind_account(&h.f, 400, vec![Some(none.clone())]);
    assert!(h.usable(), "due evidence still covers this decision");
    account.wait_passes(1);
    assert!(!h.usable(), "revoked: {}", h.describe());
    drop(account);
    seed_covered(&h, 1000.0);
    let account = bind_account(&h.f, 0, vec![Some(none)]);
    assert!(
        !h.usable(),
        "expired evidence covers nothing: {}",
        h.describe()
    );
    account.wait_passes(1);
    assert!(!h.usable(), "{}", h.describe());
    assert_eq!(h.menu_entry()["quota"]["credits"], "none");
}

/// Cold routing: an account that was never read through the authenticated path and
/// whose rollout shows an exhausted plan is excluded by the first decision (nothing
/// is assumed); the load starts the background read, and the next decision is covered
/// by what the provider reported.
#[test]
fn cold_routing_starts_the_read_and_the_next_decision_is_covered() {
    let h = renewal_homes();
    forget_cli(&h);
    h.one(
        &h.native(),
        &[limits_line(
            T1,
            Some("codex"),
            json!({"primary":full(100.0)}),
        )],
    );
    let account = bind_account(&h.f, 400, vec![Some(covered_hundred())]);
    assert!(!h.usable(), "first decision: {}", h.describe());
    account.wait_passes(1);
    assert!(h.usable(), "second decision: {}", h.describe());
}

/// Concurrent decisions and a Settings request share one pass and one read, and none
/// of them waits for it.
#[test]
fn concurrent_decisions_and_settings_share_one_renewal_and_none_waits() {
    let h = renewal_homes();
    seed_covered(&h, 1000.0);
    let account = bind_account(&h.f, 600, vec![Some(covered_hundred())]);
    let took: Vec<std::time::Duration> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let began = std::time::Instant::now();
                    h.usable();
                    began.elapsed()
                })
            })
            .collect();
        // The Settings screen asks too.
        credit_renewal::request(&h.f.base.join("state"));
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(took.iter().all(|t| *t < PROMPT), "{took:?}");
    account.wait_passes(1);
    assert_eq!((account.passes(), account.reads.load(SeqCst)), (1, 1));
    assert_eq!(account.foreign(), 0);
    assert!(h.usable());
}

/// No refresh storm: hundreds of loads inside one floor start one pass and one read.
#[test]
fn many_decisions_start_one_pass_and_one_read() {
    let h = renewal_homes();
    seed_covered(&h, 1000.0);
    let account = bind_account(&h.f, 0, vec![Some(covered_hundred()); 4]);
    for _ in 0..300 {
        h.f.load().unwrap();
    }
    account.wait_passes(1);
    account.quiet();
    assert_eq!((account.passes(), account.reads.load(SeqCst)), (1, 1));
    // Past the floor the cadence still holds: the observation is fresh, so a new
    // pass reads nothing.
    account.advance(30.0);
    for _ in 0..50 {
        h.f.load().unwrap();
    }
    account.wait_passes(2);
    account.quiet();
    assert_eq!((account.passes(), account.reads.load(SeqCst)), (2, 1));
}

/// Timely shutdown: once the renewal is ended no pass starts, whatever asks.
#[test]
fn ending_the_renewal_starts_nothing() {
    let h = renewal_homes();
    seed_covered(&h, 1000.0);
    let account = bind_account(&h.f, 0, vec![Some(covered_hundred())]);
    let state = h.f.base.join("state");
    credit_renewal::unbind(&state);
    assert!(!credit_renewal::request(&state));
    h.f.load().unwrap();
    assert!(!h.usable());
    account.quiet();
    assert_eq!((account.passes(), account.reads.load(SeqCst)), (0, 0));
}

/// The real dispatch hooks, not the resolver alone: the automatic worker and review
/// route, the menu (recommendation) and coordinator Auto each exclude expired covering
/// credits without a provider read (the unbound control and the bound account alike)
/// and follow the background renewal.
#[test]
fn every_automatic_selection_entry_is_cache_only_and_follows_the_background_renewal() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let evidence = cortex_core::routing::Evidence::default();
    let h = renewal_homes();
    let provider = ConfiguredRoutes {
        environment: h.f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = h.f.base.join("project");
    let worker = || {
        provider
            .worker_route(
                &root,
                "worker-code-reviewer",
                &json!({}),
                &evidence,
                false,
                None,
            )
            .is_ok_and(|s| s.connection == RENEWAL_CONN)
    };
    let menu = || {
        provider.menu(&root, &evidence).unwrap()["tiers"]["standard"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["model"] == "sol" && e["state"] == "available")
    };
    for (name, entry) in [
        ("worker and review route", &worker as &dyn Fn() -> bool),
        ("menu", &menu),
    ] {
        seed_covered(&h, 1000.0);
        assert!(!entry(), "{name}: unbound control");
        let account = bind_account(&h.f, 600, vec![Some(covered_hundred())]);
        assert!(
            !entry(),
            "{name}: expired evidence is not read by the decision"
        );
        account.wait_passes(1);
        assert!(entry(), "{name}: renewed by the background pass");
        assert_eq!(
            (account.reads.load(SeqCst), account.foreign()),
            (1, 0),
            "{name}"
        );
    }
    // Coordinator Auto.
    let f = auto_fixture(&[("codex-acp", "sol", false)]);
    rekey(&f);
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let auto = || {
        provider
            .auto_coordinator_pin(
                &f.base.join("project"),
                &classified([1, 1, 1, 1, 1, 1, 1], 0.9),
                "balanced",
                true,
                "auto",
            )
            .unwrap()
            .is_some()
    };
    seed_cli(&f, ago(1000.0), covered_hundred());
    assert!(!auto(), "coordinator Auto: unbound control");
    let account = bind_account(&f, 600, vec![Some(covered_hundred())]);
    assert!(
        !auto(),
        "coordinator Auto: expired evidence is not read by the decision"
    );
    account.wait_passes(1);
    assert!(auto(), "coordinator Auto: renewed by the background pass");
    assert_eq!((account.reads.load(SeqCst), account.foreign()), (1, 0));
}

// ---- Several accounts: the pass is per connection and nothing waits for it ----
//
// Two registered Codex accounts behind the real dispatch hooks, whose injected
// provider answers after a real delay.

const OTHER_CONN: &str = "cn_0123456789cd";
/// Register a second Codex connection that copies the fixture connection's record
/// and catalogue under `id`.
fn add_connection(f: &Fixture, id: &str) {
    let path = "config/cortex/connections.json";
    let mut registry: Value =
        serde_json::from_slice(&std::fs::read(f.base.join(path)).unwrap()).unwrap();
    let mut record = registry["connections"][RENEWAL_CONN].clone();
    record["id"] = json!(id);
    registry["connections"][id] = record;
    f.write(path, &registry);
    let from = f.base.join(format!("state/cortex/catalog/{RENEWAL_CONN}"));
    let to = f.base.join(format!("state/cortex/catalog/{id}"));
    std::fs::DirBuilder::new().mode(0o700).create(&to).unwrap();
    for file in std::fs::read_dir(&from).unwrap() {
        let file = file.unwrap().path();
        let mut snapshot: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for entry in snapshot["entries"].as_array_mut().unwrap() {
            entry["connection_id"] = json!(id);
            entry["route"]["connection_id"] = json!(id);
            entry["route"].as_object_mut().unwrap().remove("id");
            let route = format!(
                "xr_{}",
                &digest(&serde_json::to_vec(&entry["route"]).unwrap())[..24]
            );
            entry["route"]["id"] = json!(route);
        }
        let target = to.join(file.file_name().unwrap());
        std::fs::write(&target, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
/// The connection the automatic worker and review route picks, through the real
/// dispatch hook (`None`: no route is eligible).
fn worker_connection(h: &Homes) -> Option<String> {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let provider = ConfiguredRoutes {
        environment: h.f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    provider
        .worker_route(
            &h.f.base.join("project"),
            "worker-code-reviewer",
            &json!({}),
            &cortex_core::routing::Evidence::default(),
            false,
            None,
        )
        .ok()
        .map(|s| s.connection.to_string())
}
/// Two accounts. `OTHER_CONN` is exhausted without credits (so it never decides the
/// route) and due for a read; `RENEWAL_CONN` is a covered 100% plan whose credits
/// expired by age.
fn two_accounts() -> Homes {
    let h = renewal_homes();
    add_connection(&h.f, OTHER_CONN);
    forget_cli(&h);
    let none = json!({"primary":cli_window(100),"credits":cli_none()});
    seed_cli_of(&h.f, OTHER_CONN, ago(1000.0), none);
    seed_cli_of(&h.f, RENEWAL_CONN, ago(1000.0), covered_hundred());
    h
}

/// A slow account that is read first in the pass and does not decide the route never
/// delays a decision, and the account that decides it is renewed by the same pass
/// once the slow read ends, each account read once.
#[test]
fn a_slow_unrelated_account_never_delays_a_decision() {
    let h = two_accounts();
    let none = json!({"primary":cli_window(100),"credits":cli_none()});
    let fleet = bind_fleet(
        &h.f,
        vec![
            (OTHER_CONN, 1500, vec![Some(none)]),
            (RENEWAL_CONN, 0, vec![Some(covered_hundred())]),
        ],
    );
    let began = std::time::Instant::now();
    let chosen = worker_connection(&h);
    let waited = began.elapsed();
    assert!(
        !matches!(chosen.as_deref(), Some(RENEWAL_CONN | OTHER_CONN)),
        "expired evidence stays excluded for now: {chosen:?}"
    );
    assert!(waited < PROMPT, "waited {waited:?}");
    fleet.wait_passes(1);
    assert_eq!(worker_connection(&h).as_deref(), Some(RENEWAL_CONN));
    assert_eq!(fleet.account(RENEWAL_CONN).reads.load(SeqCst), 1);
    assert_eq!(fleet.account(OTHER_CONN).reads.load(SeqCst), 1);
    assert_eq!(fleet.foreign(), 0);
}

/// A connection in backoff (its last read failed) is not read again inside the
/// cadence while an unrelated read runs, and nothing waits for either.
#[test]
fn a_connection_in_backoff_is_not_read_and_not_waited_for() {
    let h = two_accounts();
    // The account's last read failed: expired evidence, fresh probe.
    let outcome =
        cli_usage::refresh(&h.f.base.join("state"), RENEWAL_CONN, clock(), || None).unwrap();
    assert_eq!(outcome, cli_usage::Refresh::Checked { ok: false });
    let none = json!({"primary":cli_window(100),"credits":cli_none()});
    let fleet = bind_fleet(
        &h.f,
        vec![
            (OTHER_CONN, 1500, vec![Some(none)]),
            (RENEWAL_CONN, 0, vec![Some(covered_hundred())]),
        ],
    );
    let began = std::time::Instant::now();
    // The fixture's Claude account still serves the role; no Codex account does.
    let chosen = worker_connection(&h);
    assert!(
        !matches!(chosen.as_deref(), Some(RENEWAL_CONN | OTHER_CONN)),
        "expired evidence stays excluded: {chosen:?}"
    );
    assert!(began.elapsed() < PROMPT, "waited {:?}", began.elapsed());
    fleet.wait_passes(1);
    assert_eq!(
        fleet.account(RENEWAL_CONN).reads.load(SeqCst),
        0,
        "backoff: not read"
    );
    assert_eq!(fleet.account(OTHER_CONN).reads.load(SeqCst), 1);
}

/// A connection another process is reading is neither waited for nor read again: the
/// pass sees the lock held and leaves it, the decision excludes the expired route at
/// once, and the injected provider is never called.
#[test]
fn a_connection_another_process_is_reading_is_neither_waited_for_nor_read() {
    let h = renewal_homes();
    seed_covered(&h, 1000.0);
    let fleet = bind_account(&h.f, 0, vec![Some(covered_hundred())]);
    let quota = h.f.base.join("state/cortex/quota");
    let lock = cortex_core::store::locks::AccessLock::acquire(
        &quota.join(format!("{RENEWAL_CONN}.cli-probe.lock")),
        true,
        true,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let began = std::time::Instant::now();
    let chosen = worker_connection(&h);
    assert_ne!(chosen.as_deref(), Some(RENEWAL_CONN));
    assert!(began.elapsed() < PROMPT, "waited {:?}", began.elapsed());
    fleet.wait_passes(1);
    drop(lock);
    assert_eq!(fleet.reads.load(SeqCst), 0, "no duplicate poll");
}

// ---- Holds and the pass snapshot ----

/// Codex (`RENEWAL_CONN`, covered 100% credits last read 1000 s ago) and Claude, both
/// preferred for review.
fn local_world() -> Homes {
    let h = renewal_homes();
    let mut rules: Value = serde_json::from_slice(
        &std::fs::read(h.f.base.join("config/cortex/routing.json")).unwrap(),
    )
    .unwrap();
    rules["models"]["claude-agent-acp"]["policy"]["sonnet"]["preferred_for"] = json!(["review"]);
    h.f.write("config/cortex/routing.json", &rules);
    seed_covered(&h, 1000.0);
    h
}
fn edit_rules(h: &Homes, edit: impl FnOnce(&mut Value)) {
    let path = h.f.base.join("config/cortex/routing.json");
    let mut rules: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut rules);
    h.f.write("config/cortex/routing.json", &rules);
}
/// The review dispatch through the real hook: the chosen connection and how long it took.
fn review_dispatch(
    h: &Homes,
    evidence: &cortex_core::routing::Evidence,
) -> (Option<String>, std::time::Duration) {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let provider = ConfiguredRoutes {
        environment: h.f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let began = std::time::Instant::now();
    let chosen = provider
        .worker_route(
            &h.f.base.join("project"),
            "worker-code-reviewer",
            &json!({}),
            evidence,
            false,
            None,
        )
        .ok()
        .map(|s| s.connection.to_string());
    (chosen, began.elapsed())
}

/// Every way a decision's own filters can leave the Codex account out of play (worker
/// provider allow-list, deny rule, a model that is not enabled, a typed provider
/// hold), and the control with no exclusion, return promptly on the healthy Claude
/// account while the slow provider is read only by the background pass.
#[test]
fn a_decision_never_waits_for_a_provider_whatever_its_filters_leave_in_play() {
    type Edit = fn(&mut Value);
    let hold = json!({"connection_id":RENEWAL_CONN,"model":null,
        "expires_at":"2100-01-01T00:00:00+00:00","reason":"provider_unavailable"});
    let table: Vec<(&str, Edit, Option<Value>)> = vec![
        (
            "worker provider allow-list",
            |r| r["providers"] = json!(["claude-agent-acp"]),
            None,
        ),
        ("deny rule", |r| r["deny"] = json!(["codex-acp/*"]), None),
        (
            "model not enabled",
            |r| r["enabled"]["codex-acp"] = json!([]),
            None,
        ),
        ("typed provider hold", |_| {}, Some(hold)),
        ("no exclusion", |_| {}, None),
    ];
    for (name, edit, hold) in table {
        let h = local_world();
        edit_rules(&h, edit);
        let fleet = bind_account(&h.f, SLOW_MS, vec![Some(covered_hundred())]);
        let evidence = cortex_core::routing::Evidence {
            unavailable: hold.into_iter().collect(),
            ..Default::default()
        };
        let (chosen, waited) = review_dispatch(&h, &evidence);
        assert_eq!(chosen.as_deref(), Some("cn_claude"), "{name}");
        assert!(waited < PROMPT, "{name}: waited {waited:?}");
        assert!(
            credit_age(&h.f) > 900.0,
            "{name}: the decision did not read the provider"
        );
        fleet.wait_passes(1);
        assert_eq!(fleet.foreign(), 0, "{name}");
    }
}

/// Coordinator Auto never waits for a provider, whatever its pool: a pool whose only
/// model is on expired covering credits has no route yet, and has one once the
/// background pass renewed them.
#[test]
fn coordinator_auto_never_waits_for_a_provider() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    for pool in ["claude-agent-acp", "codex-acp"] {
        let model = if pool == "codex-acp" { "sol" } else { "sonnet" };
        let f = auto_fixture(&[(pool, model, false)]);
        rekey(&f);
        seed_cli(&f, ago(1000.0), covered_hundred());
        let fleet = bind_account(&f, SLOW_MS, vec![Some(covered_hundred())]);
        let provider = ConfiguredRoutes {
            environment: f.environment(),
            relay: PathBuf::from("/bin/true"),
        };
        let pin = || {
            provider
                .auto_coordinator_pin(
                    &f.base.join("project"),
                    &classified([1, 1, 1, 1, 1, 1, 1], 0.9),
                    "balanced",
                    true,
                    "auto",
                )
                .unwrap()
        };
        let began = std::time::Instant::now();
        let first = pin();
        let waited = began.elapsed();
        assert!(waited < PROMPT, "{pool}: waited {waited:?}");
        assert_eq!(first.is_some(), pool == "claude-agent-acp", "{pool}");
        assert!(credit_age(&f) > 900.0, "{pool}: no synchronous read");
        fleet.wait_passes(1);
        assert!(pin().is_some(), "{pool}: a route once renewed");
        assert_eq!(fleet.foreign(), 0, "{pool}");
    }
}

/// A typed availability hold excludes a route before any of its usage is read, and
/// still excludes it: the coordinator pass never observes the held connection.
#[test]
fn a_typed_hold_excludes_a_coordinator_route_before_its_usage_is_read() {
    use std::sync::{Arc, Mutex};
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = auto_fixture(&[
        ("codex-acp", "sol", false),
        ("claude-agent-acp", "sonnet", false),
    ]);
    rekey(&f);
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let hold = json!({"connection_id":RENEWAL_CONN,"model":null,
        "expires_at":"2100-01-01T00:00:00+00:00","reason":"provider_unavailable"});
    let read = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = read.clone();
    let pin = workspace_service::native_routes::with_quota_snapshots(
        move |connection| {
            seen.lock().unwrap().push(connection.to_owned());
            json!({})
        },
        || {
            provider
                .auto_coordinator_pin_held(
                    &f.base.join("project"),
                    &classified([1, 1, 1, 1, 1, 1, 1], 0.9),
                    "balanced",
                    true,
                    "auto",
                    &[hold.clone()],
                )
                .unwrap()
                .unwrap()
        },
    );
    assert_eq!(pin["resolution"]["selection"]["model"], "sonnet", "{pin}");
    let read = read.lock().unwrap();
    assert!(read.iter().any(|c| c == "cn_claude"), "{read:?}");
    assert!(
        !read.iter().any(|c| c == RENEWAL_CONN),
        "the held account was read: {read:?}"
    );
}

/// Passive readers never wait and never renew synchronously: a loader, the listing
/// and the option projection return at once on an eligible account with expired
/// covering credits and a slow provider, and leave the cache as it was.
#[test]
fn loaders_and_projections_never_wait_for_a_provider() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let h = local_world();
    let fleet = bind_account(&h.f, SLOW_MS, vec![Some(covered_hundred())]);
    let provider = ConfiguredRoutes {
        environment: h.f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = h.f.base.join("project");
    let began = std::time::Instant::now();
    h.f.load().unwrap();
    assert!(!provider.listing(&root).is_empty());
    let _ = provider.options(&root, &json!({}));
    let waited = began.elapsed();
    assert!(
        waited < std::time::Duration::from_millis(800),
        "waited {waited:?}"
    );
    assert!(credit_age(&h.f) > 900.0, "no synchronous renewal");
    fleet.wait_passes(1);
    // The background pass renewed it for the next decision.
    assert!(credit_age(&h.f) < 60.0);
    assert_eq!(fleet.reads.load(SeqCst), 1);
    assert_eq!(fleet.foreign(), 0);
}

/// A task that names a settings profile routes under that profile, whatever the machine's
/// active files say; a task that names none keeps following them (the global default).
#[test]
fn a_task_routes_under_its_pinned_profile_and_others_follow_the_machine_files() {
    use workspace_service::{native_routes::ConfiguredRoutes, native_runtime::NativeRoutes};
    let f = Fixture::new();
    let denying = json!({"model_policy_version":2,"enabled":{"codex-acp":["fixture-model"]},
        "models":{"codex-acp":{"auto":["fixture-model"],"tiers":{"fixture-model":["light","standard"]}}},
        "pin":{"general":"codex-acp/fixture-model"},"deny":["codex-acp/fixture-model"]});
    f.write(
        "config/cortex/routing-profiles.json",
        &json!({"format":2,"active":null,"applied":null,"pending":null,"profiles":{
            "profile-2":{"description":"","sections":["routing"],"settings":{"routing":denying}}}}),
    );
    let provider = ConfiguredRoutes {
        environment: f.environment(),
        relay: PathBuf::from("/bin/true"),
    };
    let root = f.base.join("project");
    let global = json!({"model":"fixture-model","effort":""});
    assert!(
        provider.task_route(&root, &global).is_ok(),
        "the machine files allow the model"
    );
    let mut under = global.clone();
    under["profile"] = json!({"id":"profile-2"});
    provider.pin_profile_settings(&mut under).unwrap();
    assert!(under["profile"]["digest"].is_string());
    assert!(
        provider.task_route(&root, &under).is_err(),
        "the pinned profile denies the model for this task"
    );
    // Editing the machine files afterwards changes neither side: the task keeps its snapshot.
    f.write("config/cortex/routing.json", &denying);
    assert!(provider.task_route(&root, &under).is_err());
    // A reference that was never pinned cannot fall back to the live profile.
    let mut unpinned = global.clone();
    unpinned["profile"] = json!({"id":"profile-2"});
    assert_eq!(
        code(provider.task_route(&root, &unpinned)),
        "task_profile_unpinned"
    );
}

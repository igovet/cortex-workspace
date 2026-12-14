//! The settings assistant against disposable roots and an injected model: the
//! injected run drives the real tool channel (JSON-RPC `tools/call` through the
//! channel handler), so every effect goes through the service's own save paths.
use super::*;
use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

type Hook = Arc<dyn Fn(Strategy) -> std::result::Result<Chosen, &'static str> + Send + Sync>;
fn hooks() -> &'static Mutex<Vec<(PathBuf, Hook)>> {
    static HOOKS: OnceLock<Mutex<Vec<(PathBuf, Hook)>>> = OnceLock::new();
    HOOKS.get_or_init(Default::default)
}
pub(super) fn injected(
    state: &Path,
    strategy: Strategy,
) -> Option<std::result::Result<Chosen, &'static str>> {
    let hook = hooks()
        .lock()
        .unwrap()
        .iter()
        .find(|(s, _)| s == state)
        .map(|(_, h)| h.clone())?;
    Some(hook(strategy))
}

pub(super) fn injected_explicit(
    state: &Path,
    strategy: Strategy,
    selected: &crate::native_routes::SelectedRoute,
) -> Option<std::result::Result<Chosen, &'static str>> {
    injected(state, strategy).map(|result| {
        result.map(|mut chosen| {
            chosen.route =
                json!({"engine":selected.engine(),"model":selected.model(),"selection":"explicit"});
            chosen
        })
    })
}

type PublishHook = Arc<dyn Fn(&Path) + Send + Sync>;
fn publish_hooks() -> &'static Mutex<Vec<(PathBuf, &'static str, PublishHook)>> {
    static HOOKS: OnceLock<Mutex<Vec<(PathBuf, &'static str, PublishHook)>>> = OnceLock::new();
    HOOKS.get_or_init(Default::default)
}
/// Called at a named point of a finishing reply, so a test can observe what the
/// chat and the busy slot show there: `before_publish` (nothing written, no lock),
/// `written` (end entry on disk, chat lock held, run not yet ended) and `published`
/// (lock released, the run's slot row still exists).
pub(super) fn stage(point: &str, state: &Path) {
    let hook = publish_hooks()
        .lock()
        .unwrap()
        .iter()
        .find(|(s, p, _)| s == state && *p == point)
        .map(|(_, _, h)| h.clone());
    if let Some(hook) = hook {
        hook(state);
    }
}

struct Fixture {
    root: PathBuf,
    config: crate::Config,
}
impl Fixture {
    fn new() -> Self {
        assert!(
            workspace_protocol::channel::current().is_dev(),
            "these tests need the dev channel's isolated roots"
        );
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "cw-sa-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["config", "workspace"] {
            crate::local::private_tree(&root.join(name)).unwrap();
        }
        crate::local::private_tree(&root.join("config/cortex")).unwrap();
        let mut launch = crate::LaunchSpec::bare();
        launch.dev_config = Some(root.join("config"));
        let config = crate::Config {
            runtime_dir: root.join("run"),
            state_dir: root.join("workspace"),
            allowed_root: root.clone(),
            launch,
            request_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_millis(100),
            event_capacity: 16,
        };
        Self { root, config }
    }
    fn state(&self) -> &Path {
        &self.config.state_dir
    }
    /// Run `observe` after the next reply wrote its end state, before its slot goes.
    fn published(&self, observe: impl Fn(&Path) + Send + Sync + 'static) {
        self.at("published", observe);
    }
    /// Run `observe` at the named point of a finishing reply (see `stage`).
    fn at(&self, point: &'static str, observe: impl Fn(&Path) + Send + Sync + 'static) {
        publish_hooks()
            .lock()
            .unwrap()
            .push((self.state().to_owned(), point, Arc::new(observe)));
    }
    /// The next injected run: `script` sees the instructions, the prompt and the tool channel.
    fn model(
        &self,
        seen: Arc<Mutex<Vec<(Strategy, String, String)>>>,
        script: impl Fn(&Arc<dyn Handler>) -> std::result::Result<String, &'static str>
            + Send
            + Sync
            + 'static,
    ) {
        let script = Arc::new(script);
        let hook: Hook = Arc::new(move |strategy| {
            let (seen, script) = (seen.clone(), script.clone());
            Ok(Chosen {
                route: json!({"engine":"codex-acp","model":"fake","strategy":format!("{strategy:?}")}),
                run: Box::new(move |system, prompt, handler, _| {
                    seen.lock()
                        .unwrap()
                        .push((strategy, system.to_owned(), prompt.to_owned()));
                    script(&handler)
                }),
            })
        });
        hooks()
            .lock()
            .unwrap()
            .push((self.state().to_owned(), hook));
    }
    // Exercise the underlying writer directly. The model channel cannot reach it.
    fn owner_checks(&self, selected: Option<&[&str]>) -> Toolbox {
        Toolbox {
            config: self.config.clone(),
            entry: "owner-test".into(),
            target: json!({"kind":"active"}),
            goal: "balanced",
            selected: selected.map(|ids| {
                ids.iter()
                    .map(|m| ("codex-acp".into(), (*m).into()))
                    .collect()
            }),
        }
    }
    fn write_private(&self, path: &Path, value: &Value) {
        crate::local::private_tree(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    fn inventory(&self) -> Value {
        let suites: [(&str, &[&str]); 3] = [
            ("claude-agent-acp", &["opus", "sonnet", "haiku"]),
            (
                "codex-acp",
                &[
                    "gpt-6.2-sol",
                    "gpt-6.2-astra",
                    "gpt-6-luna",
                    "gpt-6.1-terra",
                ],
            ),
            ("opencode", &["openkodo/demo"]),
        ];
        let env = config_read::environment(&self.config).unwrap();
        let mut registry = json!({"schema_version":1,"connections":{}});
        let mut enabled = json!({});
        let mut selected = Vec::new();
        for (i, (engine, models)) in suites.into_iter().enumerate() {
            let connection = format!("cn_{i:012x}");
            let reg = &mut registry["connections"][&connection];
            let launch = json!(["/bin/true"]);
            let fingerprint = super::super::files::revision(
                &serde_json::to_vec(&json!({
                    "engine":engine,"provider":"oracle","endpoint":null,"launch_command":launch
                }))
                .unwrap(),
            );
            *reg = json!({"id":connection,"name":engine,"engine":engine,"provider":"oracle","endpoint":null,
                "auth_mode":"native_account","key_kind":null,"launch_command":launch,"qualified":true,"state":"configured",
                "created_at":"2026-11-12T00:00:00Z","updated_at":"2026-11-12T00:00:00Z",
                "approved_fingerprint":fingerprint,"max_concurrent_sessions":4,
                "credential_ref":{"kind":"engine_native_dir","path":self.root.join("credentials"),"owned":false}});
            enabled[engine] = json!(models);
            let mut rows = Vec::new();
            let snap = format!("cs_{i:012x}");
            for model in models {
                selected.push(json!({"engine":engine,"id":model}));
                let mut pairs: Vec<_> = ["low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .map(|e| ("thought_level".to_owned(), e.to_owned()))
                    .collect();
                pairs.sort();
                let id = crate::native_routes::catalog_route_id(
                    &json!(engine),
                    &json!(connection),
                    &json!(model),
                    pairs.clone(),
                );
                rows.push(json!({"route":{"id":id,"engine":engine,"connection_id":connection,
                    "model":model,"supported_parameters":pairs},"connection_id":connection,
                    "catalog_snapshot_id":snap,"model_name":model,"label":model,"disambiguated_label":model,
                    "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                        "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}}));
            }
            self.write_private(&env.state.join("cortex/catalog").join(&connection).join(format!("{snap}.json")),
                &json!({"snapshot_id":snap,"created_at":"2026-11-12T00:00:00Z","unavailable_reason":null,"entries":rows}));
        }
        crate::local::private_tree(&self.root.join("credentials")).unwrap();
        self.write_private(&env.config.join("cortex/connections.json"), &registry);
        switch_on(self, enabled);
        json!(selected)
    }
    fn act(&self, params: Value) -> Result<Value> {
        run(&self.config, &params)
    }
    fn settled(&self, reply: &Value) -> Value {
        let id = reply["entryId"].as_str().unwrap().to_owned();
        let started = Instant::now();
        loop {
            let polled = self.act(json!({"action":"poll","entryId":id})).unwrap();
            if polled["entry"]["state"] != "running" {
                return polled;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the reply never settled"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        hooks().lock().unwrap().retain(|(s, _)| s != self.state());
        publish_hooks()
            .lock()
            .unwrap()
            .retain(|(s, _, _)| s != self.state());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One `tools/call` through the channel's JSON-RPC handler: `(isError, parsed reply text)`.
fn call(handler: &Arc<dyn Handler>, name: &str, arguments: Value) -> (bool, Value) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let reply = runtime
        .block_on(
            handler.handle(json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}})),
        )
        .unwrap()
        .unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    (
        reply["result"]["isError"] == true,
        serde_json::from_str(text).unwrap_or_else(|_| json!({"unparsed":text})),
    )
}
#[test]
fn preset_preview_is_deterministic_and_does_not_dispatch_or_write_until_confirmed() {
    let f = Fixture::new();
    let models = f.inventory();
    let log = seen();
    f.model(log.clone(), |_| panic!("a preset started a model"));
    let owner = f.root.join("config/cortex");
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({"version":1,"servers":{}}),
    );
    let routing_before = std::fs::read(owner.join("routing.json")).unwrap();
    let mut previous = Vec::new();
    for (goal, name, coordinator, impl_model, review) in [
        (
            "saving",
            "economy",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "sonnet",
        ),
        ("balanced", "balance", "opus", "gpt-6.2-sol", "sonnet"),
        ("quality", "quality", "gpt-6.2-astra", "gpt-6.2-sol", "opus"),
    ] {
        let start = json!({"action":"start","goal":goal,"models":models,
            "assistantModel":{"engine":"codex-acp","id":"not-a-real-model"},
            "target":{"kind":"saved_profile","name":name}});
        let a = f.act(start.clone()).unwrap();
        let b = f.act(start).unwrap();
        let a = &a["preview"];
        let b = &b["preview"];
        assert_ne!(a["id"], b["id"]);
        assert_eq!(a["sections"], b["sections"]);
        assert_eq!(a["coordinator"]["model"], coordinator);
        assert_eq!(a["work"]["implementation"]["primary"]["model"], impl_model);
        assert_ne!(a["work"]["implementation"]["backup"]["model"], impl_model);
        assert_eq!(a["work"]["review"]["primary"]["model"], review);
        assert_eq!(a["reference"], "absent");
        assert_eq!(a["sections"].as_array().unwrap().len(), 6);
        let mcp = each(&a["sections"])
            .find(|s| s["section"] == "mcp_policy")
            .unwrap();
        assert_eq!(mcp["disposition"], "unchanged");
        assert!(each(&a["reasons"]).any(|r| r.as_str().unwrap().contains("not applicable")));
        assert_eq!(
            std::fs::read(owner.join("routing.json")).unwrap(),
            routing_before
        );
        assert_eq!(
            f.act(json!({"action":"confirm","previewId":a["id"]}))
                .unwrap_err()
                .code,
            "preview_stale"
        );
        let applied = f
            .act(json!({"action":"confirm","previewId":b["id"]}))
            .unwrap();
        assert_eq!(applied["applied"]["profile"]["activated"], false);
        assert_eq!(
            std::fs::read(owner.join("routing.json")).unwrap(),
            routing_before
        );
        let all: Value =
            serde_json::from_slice(&std::fs::read(owner.join("routing-profiles.json")).unwrap())
                .unwrap();
        assert!(all["active"].is_null());
        let saved = &all["profiles"][name]["settings"];
        assert!(saved.get("mcp_servers").is_none());
        assert_eq!(
            saved["routing"]["providers"],
            json!(["claude-agent-acp", "codex-acp"])
        );
        assert_eq!(
            saved["routing"]["enabled"]["opencode"],
            json!(["openkodo/demo"])
        );
        assert!(saved["routing"]["models"].get("opencode").is_none());
        assert_eq!(
            saved["user_defaults"]["defaults"]["coordinator"]["model"],
            coordinator
        );
        assert_eq!(
            saved["routing"]["models"]["claude-agent-acp"]["auto"]
                .as_array()
                .unwrap()
                .contains(&json!("opus")),
            goal != "saving"
        );
        previous.push(saved["routing"].clone());
    }
    assert!(previous.windows(2).all(|pair| pair[0] != pair[1]));
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn named_replacement_compares_against_infinity_and_undo_restores_the_prior_profile() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({
            "version":1,"servers":{"tools":{"command":"/never/launch","enabled":true,
            "allowed_tools":["read"],"read_only_tools":["read"],"network":false}}
        }),
    );
    let profiles_path = owner.join("routing-profiles.json");
    let get_profiles =
        || -> Value { serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap() };
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(&f.config, &json!({"action":"profile","verb":"create","name":"infinity",
        "expected_revision":view["tokens"]["routing_profiles"],"expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now()+Duration::from_secs(5)).unwrap();
    let infinity = get_profiles()["profiles"]["infinity"].clone();
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":models}))
            .unwrap_err()
            .code,
        "protected_reference"
    );
    let active_bytes = || {
        [
            "routing.json",
            "defaults.json",
            "connections.json",
            "mcp-servers.json",
            "model-availability.json",
            "auxiliary-models.json",
        ]
        .map(|name| std::fs::read(owner.join(name)).ok())
    };
    // Keep membership fixed, but give the live server more tools than the
    // reference. Preview must compare the exact goal policy, not the live one.
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({
            "version":1,"servers":{"tools":{"command":"/never/launch","enabled":true,
            "allowed_tools":["read","write"],"read_only_tools":["read"],"network":true,
            "always_load_tools":["read","write"],"env":{"TOKEN":"fixture-private-value"}}}
        }),
    );
    let active_before = active_bytes();
    let stage = |goal, name, replace| {
        f.act(json!({"action":"start","goal":goal,"models":models,
            "target":{"kind":"saved_profile","name":name,"replace":replace}}))
            .map(|reply| reply["preview"].clone())
    };
    let confirm = |p: &Value| f.act(json!({"action":"confirm","previewId":p["id"]}));
    let undo = |id: &Value| f.act(json!({"action":"undo","revisionId":id}));
    let targets = [
        ("economy", "saving", "quality", 1),
        ("balance", "balanced", "saving", 2),
        ("quality", "quality", "balanced", 4),
    ];
    let mut previous_revision = None;
    for (name, goal, initial, cap) in targets {
        let create = stage(initial, name, false).unwrap();
        assert_eq!(create["reference"], "present");
        let created = confirm(&create).unwrap();
        assert_eq!(created["applied"]["profile"]["kind"], "created_inactive");
        assert_eq!(created["applied"]["profile"]["activated"], false);
        assert_eq!(active_bytes(), active_before);
        assert_eq!(get_profiles()["profiles"]["infinity"], infinity);
        let before = get_profiles();
        assert_eq!(stage(goal, name, false).unwrap_err().code, "profile_exists");
        assert_eq!(get_profiles(), before);

        let preview = stage(goal, name, true).unwrap();
        assert_eq!(preview["reference"], "present");
        assert_eq!(preview["activeProfile"], "infinity");
        assert_eq!(preview["sections"][0]["infinity"]["status"], "compared");
        assert!(each(&preview["sections"][0]["infinity"]["sections"])
            .any(|s| s["section"] == "providers" && s["count"].as_u64().unwrap() > 0));
        let section = |name| {
            each(&preview["sections"])
                .find(|s| s["section"] == name)
                .unwrap()
        };
        let mcp = section("mcp_policy");
        assert_eq!(
            mcp["disposition"],
            if goal == "quality" {
                "preserved"
            } else {
                "changed"
            }
        );
        assert_eq!(
            mcp["active"]["count"],
            if goal == "quality" { 0 } else { 1 }
        );
        assert_eq!(mcp["active"]["diff"], json!([]));
        assert_eq!(mcp["infinity"]["status"], "compared");
        assert_eq!(mcp["infinity"]["count"], 1);
        assert_eq!(mcp["infinity"]["changed"], 1);
        let limits = section("connection_limits");
        assert_eq!(limits["infinity"]["status"], "compared");
        let changed = if cap == 4 { 0 } else { 2 };
        assert_eq!(limits["infinity"]["count"], changed);
        assert_eq!(each(&limits["infinity"]["slots"]).count(), changed);
        for row in each(&limits["infinity"]["slots"]) {
            assert_eq!(row["before"], 4);
            assert_eq!(row["after"], cap);
        }
        for name in ["model_availability", "auxiliary_models"] {
            assert_eq!(section(name)["disposition"], "global_only_not_saved");
        }
        let public = preview.to_string();
        for private in ["/never/launch", "fixture-private-value", "cn_000000000000"] {
            assert!(
                !public.contains(private),
                "preview exposed fixture-private data"
            );
        }
        let replaced = confirm(&preview).unwrap();
        assert_eq!(replaced["applied"]["profile"]["kind"], "replaced");
        assert_eq!(replaced["applied"]["profile"]["activated"], false);
        let after = get_profiles();
        assert_ne!(after["profiles"][name], before["profiles"][name]);
        assert_eq!(after["profiles"]["infinity"], infinity);
        assert_eq!(after["active"], "infinity");
        assert_eq!(active_bytes(), active_before);
        let settings = &after["profiles"][name]["settings"];
        assert_eq!(
            settings["mcp_servers"]["tools"]["allowed_tools"],
            if goal == "saving" {
                json!(["read"])
            } else {
                json!(["read", "write"])
            }
        );
        assert_eq!(
            settings["mcp_servers"]["tools"]["always_load_tools"],
            match goal {
                "saving" => json!([]),
                "balanced" => json!(["read"]),
                _ => json!(["read", "write"]),
            }
        );
        assert_eq!(
            settings["mcp_servers"]["tools"]["network"],
            goal != "saving"
        );
        assert_eq!(
            infinity["settings"]["mcp_servers"]["tools"]["allowed_tools"],
            json!(["read"])
        );
        assert!(settings["mcp_servers"]
            .to_string()
            .contains("read_only_tools"));
        assert!(!settings["mcp_servers"]
            .to_string()
            .contains("/never/launch"));
        assert!(settings.get("model_availability").is_none());
        assert!(settings.get("auxiliary_models").is_none());
        let slots = &settings["connections"];
        for connection in ["cn_000000000000", "cn_000000000001"] {
            assert_eq!(slots[connection]["max_concurrent_sessions"], cap);
        }
        assert_eq!(slots["cn_000000000002"]["max_concurrent_sessions"], 4);

        if let Some(old) = previous_revision {
            assert_eq!(undo(&old).unwrap_err().code, "settings_changed_since");
            assert_eq!(get_profiles(), after);
        }
        let revision = &replaced["applied"]["revision"];
        assert_eq!(
            undo(revision).unwrap()["undo"]["profile"]["kind"],
            "restored"
        );
        assert_eq!(get_profiles(), before);
        assert_eq!(active_bytes(), active_before);
        // Treat the next response as lost: read back through the passive
        // profiles surface and ensure replay cannot apply the preview again.
        let final_preview = stage(goal, name, true).unwrap();
        let applied = confirm(&final_preview).unwrap();
        let committed = get_profiles();
        assert_eq!(confirm(&final_preview).unwrap_err().code, "preview_stale");
        let view = config_read::read_passive(&f.config).unwrap();
        assert!(each(&view["config"]["profiles"]).any(|profile| profile["name"] == name));
        assert_eq!(view["config"]["active"], "infinity");
        assert_eq!(get_profiles(), committed);
        assert_eq!(committed["profiles"][name]["settings"], *settings);
        assert_eq!(active_bytes(), active_before);
        previous_revision = Some(applied["applied"]["revision"].clone());
    }
}

#[test]
fn active_mcp_policy_is_revision_bound_and_usage_only() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    let path = owner.join("mcp-servers.json");
    let live = json!({
        "version":1,"containment":"contained","x-owner-extra":{"preserve":true},
        "mcpServers":{
            "fixture-mcp-server":{"command":"/fixture/never-launch","args":["--fixture"],
                "env":{"TOKEN":"fixture-private-value"},"enabled":true,
                "allowed_tools":["fixture-read","fixture-write"],"read_only_tools":["fixture-read"],
                "coordinator_tools":["fixture-read"],"always_load_tools":["fixture-read","fixture-write"],
                "roles":["coordinator","worker"],"engines":["codex-acp"],"network":true,
                "read_paths":["/fixture/read-path"],"containment":"none","x-owner-extra":"keep"},
            "fixture-write-only":{"command":"/fixture/never-launch","enabled":false,
                "allowed_tools":["fixture-write"],"always_load_tools":["fixture-write"]}
        }
    });
    let stage = || {
        f.act(json!({"action":"start","goal":"saving","models":models}))
            .map(|r| r["preview"].clone())
    };
    let confirm = |p: &Value| f.act(json!({"action":"confirm","previewId":p["id"]}));
    let undo = |id: &Value| f.act(json!({"action":"undo","revisionId":id}));
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
    let snapshot = || {
        [
            "routing.json",
            "defaults.json",
            "connections.json",
            "mcp-servers.json",
            "model-availability.json",
            "auxiliary-models.json",
            "routing-profiles.json",
        ]
        .map(|file| std::fs::read(owner.join(file)).ok())
    };
    f.write_private(&path, &live);
    let initial = snapshot();
    let stale = stage().unwrap();
    assert_eq!(snapshot(), initial);
    let mut changed = live.clone();
    changed["x-owner-extra"]["out-of-band"] = json!(true);
    f.write_private(&path, &changed);
    let moved = snapshot();
    assert_eq!(confirm(&stale).unwrap_err().code, "preview_stale");
    assert_eq!(snapshot(), moved);

    f.write_private(&path, &live);
    let first = stage().unwrap();
    let section = each(&first["sections"])
        .find(|s| s["section"] == "mcp_policy")
        .unwrap();
    assert_eq!(section["disposition"], "changed");
    assert_eq!(section["active"]["count"], 2);
    assert_eq!(section["active"]["diff"], json!([]));
    let applied = confirm(&first).unwrap();
    assert_eq!(applied["applied"]["diffRows"]["mcp_policy"], 2);
    for private in [
        "fixture-mcp-server",
        "fixture-read",
        "fixture-private-value",
        "/fixture/",
    ] {
        assert!(!first.to_string().contains(private));
        assert!(!applied.to_string().contains(private));
    }

    let mut narrowed = live.clone();
    narrowed["mcpServers"]["fixture-mcp-server"]["allowed_tools"] = json!(["fixture-read"]);
    narrowed["mcpServers"]["fixture-mcp-server"]["always_load_tools"] = json!([]);
    narrowed["mcpServers"]["fixture-mcp-server"]["network"] = json!(false);
    narrowed["mcpServers"]["fixture-write-only"]["always_load_tools"] = json!([]);
    assert_eq!(read(), narrowed);
    let revision = &applied["applied"]["revision"];
    let committed = std::fs::read(&path).unwrap();
    f.write_private(&path, &changed);
    let moved = snapshot();
    assert_eq!(undo(revision).unwrap_err().code, "settings_changed_since");
    assert_eq!(snapshot(), moved);
    std::fs::write(&path, committed).unwrap();
    let restored = undo(revision).unwrap();
    assert!(each(&restored["undo"]["restored"]).any(|s| s == "mcp_policy"));
    assert_eq!(read(), live);
}

#[test]
fn mcp_policy_refuses_invalid_registry_and_non_overlay_values_before_writes() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    let path = owner.join("mcp-servers.json");
    let good = json!({"version":1,"servers":{"fixture-server":{
        "command":"/fixture/never-launch","allowed_tools":["read"],"network":false
    }}});
    let stage = || {
        f.act(json!({"action":"start","goal":"balanced","models":models,
        "target":{"kind":"saved_profile","name":"balance"}}))
    };
    let mut bad = good.clone();
    bad["servers"]["fixture-server"]["always_load_tools"] = json!(["not-granted"]);
    f.write_private(&path, &bad);
    let before = std::fs::read(owner.join("routing.json")).unwrap();
    let bad_bytes = std::fs::read(&path).unwrap();
    assert_eq!(stage().unwrap_err().code, "invalid_mcp_policy");
    assert_eq!(std::fs::read(&path).unwrap(), bad_bytes);
    assert_eq!(std::fs::read(owner.join("routing.json")).unwrap(), before);
    assert!(!owner.join("routing-profiles.json").exists());

    f.write_private(&path, &good);
    let view = config_read::read_passive(&f.config).unwrap();
    let token = &view["tokens"]["mcp_servers"];
    let baseline = config_action::profiles::assistant_mcp(&f.config, token)
        .unwrap()
        .current();
    for (field, value) in [
        ("allowed_tools", json!(["read", "new-grant"])),
        ("allowed_tools", json!([])),
        ("allowed_tools", json!("read")),
        ("read_only_tools", json!(["read"])),
        ("network", json!(true)),
        ("command", json!("/fixture/not-an-editable-field")),
    ] {
        let mut proposal = baseline.clone();
        proposal["fixture-server"][field] = value;
        let err = config_action::profiles::assistant_mcp_save(&f.config, token, &proposal, false)
            .unwrap_err();
        assert_eq!(err.code, "invalid_mcp_policy", "{field}");
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, good);
    }
    let preview = stage().unwrap();
    let section = each(&preview["preview"]["sections"])
        .find(|s| s["section"] == "mcp_policy")
        .unwrap();
    assert_eq!(section["disposition"], "preserved");
    assert_eq!(section["active"]["count"], 0);
    assert!(!owner.join("routing-profiles.json").exists());
}

#[test]
fn preset_requires_an_eligible_backup_and_refuses_without_writing() {
    let f = Fixture::new();
    let all = f.inventory();
    let owner = f.root.join("config/cortex");
    let path = owner.join("routing.json");
    let before = std::fs::read(&path).unwrap();
    let selected = |ids: &[&str]| {
        each(&all)
            .filter(|m| ids.iter().any(|id| m["id"] == *id))
            .cloned()
            .collect::<Vec<_>>()
    };
    let start = |ids: &[&str]| {
        f.act(
            json!({"action":"start","goal":"saving","models":selected(ids),
            "target":{"kind":"saved_profile","name":"economy"}}),
        )
    };
    assert_eq!(
        start(&["gpt-6.1-terra", "haiku"]).unwrap_err().code,
        "uncovered_backup"
    );
    let ready = start(&["gpt-6.1-terra", "gpt-6.2-sol", "haiku"]).unwrap();
    assert_eq!(
        ready["preview"]["work"]["implementation"]["primary"]["model"],
        "gpt-6.1-terra"
    );
    assert_eq!(
        ready["preview"]["work"]["implementation"]["backup"]["model"],
        "gpt-6.2-sol"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!owner.join("routing-profiles.json").exists());
}

#[test]
fn preset_distinctness_ignores_negligible_changes() {
    let a = json!({"routing":{"engines":{"codex-acp":{"auto":["a","b"]}}},
        "user_defaults":{"coordinator":{"engine":"codex-acp","model":"a"}}});
    let mut b = a.clone();
    let mut work = json!({});
    for kind in preset::WORK {
        work[kind] = json!({"primary":{"engine":"codex-acp","model":"a"}});
    }
    let mut other = work.clone();
    assert!(!preset::meaningfully_distinct(&a, &work, &b, &other));
    other["review"]["primary"]["model"] = json!("b");
    assert!(!preset::meaningfully_distinct(&a, &work, &b, &other));
    b["user_defaults"]["coordinator"]["model"] = json!("b");
    assert!(!preset::meaningfully_distinct(&a, &work, &b, &other));
    other["planning"]["primary"]["model"] = json!("b");
    assert!(preset::meaningfully_distinct(&a, &work, &b, &other));
    b = a.clone();
    other["design"]["primary"]["model"] = json!("b");
    assert!(preset::meaningfully_distinct(&a, &work, &b, &other));
}

/// Every auxiliary job of a generated configuration runs on a model of its automatic provider pool.
fn assert_auxiliary_in_pool(candidate: &Value, label: &str) {
    for job in AUX_JOBS {
        let choice = &candidate["auxiliary_models"][job];
        let engine = choice["engine"].as_str().unwrap();
        assert!(
            each(&candidate["routing"]["providers"]).any(|p| p == engine),
            "{label}/{job}: {engine} is not a provider"
        );
        assert!(
            each(&candidate["routing"]["engines"][engine]["auto"]).any(|m| *m == choice["model"]),
            "{label}/{job}: {choice} is outside the automatic pool"
        );
        assert!(
            !choice["effort"].is_null()
                && !candidate["routing"]["engines"][engine]["policy"]
                    [choice["model"].as_str().unwrap()]
                .is_null(),
            "{label}/{job}: {choice} has no policy"
        );
    }
}

#[test]
fn preset_policy_keeps_quota_families_exact_and_requires_opencode_opt_in() {
    let f = Fixture::new();
    let models = f.inventory();
    let mut view = config_read::read_passive(&f.config).unwrap();
    view["config"]["quotaObserved"] = json!({
        "claude-agent-acp":(["seven_day","seven_day_opus","seven_day_sonnet","seven_day_haiku","seven_day_fable"]
            .map(|w|json!({"window":w}))),
        "codex-acp":[{"window":"primary"},{"window":"secondary"},{"window":"unknown"}]
    });
    let tools = f.owner_checks(None);
    let current = tools.surface_values(&view);
    let selected = selection_param(&view, &json!({"models":models}))
        .unwrap()
        .unwrap();
    let (claude, codex, open_code) = ("claude-agent-acp", "codex-acp", "opencode");
    let (sol, terra, astra, luna) = (
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6.2-astra",
        "gpt-6-luna",
    );
    let section =
        |s: &Value, name: &str| each(s).find(|row| row["section"] == name).unwrap().clone();
    let mut membership = std::collections::BTreeMap::new();
    for (goal, claude_auto, codex_auto, coordinator_order, effort, owners) in [
        (
            "saving",
            vec!["haiku", "sonnet"],
            vec![luna, terra, sol],
            vec![terra, sol],
            "medium",
            [
                (terra, "sonnet"),
                ("sonnet", sol),
                (sol, terra),
                (sol, terra),
                (luna, "haiku"),
            ],
        ),
        (
            "balanced",
            vec!["haiku", "opus", "sonnet"],
            vec![luna, terra, astra, sol],
            vec!["opus", sol, astra, "sonnet"],
            "medium",
            [
                (sol, "sonnet"),
                ("sonnet", sol),
                ("sonnet", sol),
                ("opus", astra),
                ("haiku", luna),
            ],
        ),
        (
            // Quality first leaves the light and standard models (haiku, luna, terra)
            // to manual choice while two deep or flagship models remain.
            "quality",
            vec!["opus", "sonnet"],
            vec![astra, sol],
            vec![astra, "opus", sol, "sonnet"],
            "high",
            [
                (sol, astra),
                ("opus", "sonnet"),
                ("opus", astra),
                (astra, "opus"),
                (sol, "sonnet"),
            ],
        ),
    ] {
        let (candidate, work) = preset::compile(
            &view,
            &current,
            &selected,
            &[],
            goal,
            &Value::Null,
            &Value::Null,
        )
        .unwrap();
        let routes = &candidate["routing"];
        let engines = &routes["engines"];
        assert_eq!(routes["providers"], json!([claude, codex]));
        // Exact automatic-pool regression: Quality first leaves haiku, luna and terra manual-only,
        // so its auxiliary jobs use the lightest automatic model (sol); the other goals use haiku.
        assert_auxiliary_in_pool(&candidate, goal);
        let (aux_engine, aux_model) = if goal == "quality" {
            (codex, sol)
        } else {
            (claude, "haiku")
        };
        for job in AUX_JOBS {
            let choice = &candidate["auxiliary_models"][job];
            assert_eq!(choice["engine"], aux_engine, "{goal}/{job}");
            assert_eq!(choice["model"], aux_model, "{goal}/{job}");
            assert_eq!(
                choice["effort"], engines[aux_engine]["policy"][aux_model]["effortFloor"],
                "{goal}/{job}"
            );
        }
        assert_eq!(engines[claude]["auto"], json!(claude_auto));
        assert_eq!(engines[codex]["auto"], json!(codex_auto));
        // Full fixture tiers by class for every automatic model of the goal.
        let tier_rows: Vec<(&str, &str, Value)> = match goal {
            "saving" => vec![
                (claude, "haiku", json!(["standard", "light"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (codex, luna, json!(["standard", "light"])),
                (codex, terra, json!(["standard"])),
                (codex, sol, json!(["deep", "standard"])),
            ],
            "balanced" => vec![
                (claude, "haiku", json!(["standard", "light"])),
                (claude, "opus", json!(["flagship", "deep", "standard"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (codex, luna, json!(["standard", "light"])),
                (codex, terra, json!(["standard"])),
                (codex, astra, json!(["flagship", "deep", "standard"])),
                (codex, sol, json!(["deep", "standard"])),
            ],
            _ => vec![
                (claude, "opus", json!(["flagship", "deep", "standard"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (codex, astra, json!(["flagship", "deep", "standard"])),
                (codex, sol, json!(["deep", "standard"])),
            ],
        };
        for (engine, id, tiers) in tier_rows {
            assert_eq!(engines[engine]["tiers"][id], tiers, "{goal}/{id} tiers");
        }
        // Full fixture maximum effort for every automatic model of the goal.
        let effort_rows: Vec<(&str, &str, &str)> = match goal {
            "saving" => vec![
                (claude, "haiku", "medium"),
                (claude, "sonnet", "medium"),
                (codex, luna, "medium"),
                (codex, terra, "medium"),
                (codex, sol, "medium"),
            ],
            "balanced" => vec![
                (claude, "haiku", "medium"),
                (claude, "opus", "high"),
                (claude, "sonnet", "high"),
                (codex, luna, "medium"),
                (codex, terra, "high"),
                (codex, astra, "high"),
                (codex, sol, "high"),
            ],
            _ => vec![
                (claude, "opus", "max"),
                (claude, "sonnet", "xhigh"),
                (codex, astra, "max"),
                (codex, sol, "xhigh"),
            ],
        };
        for (engine, id, maximum) in effort_rows {
            assert_eq!(
                engines[engine]["policy"][id]["maxEffort"], maximum,
                "{goal}/{id} maxEffort"
            );
        }
        for (engine, id, floor) in match goal {
            "balanced" => vec![(claude, "opus", "medium"), (codex, astra, "medium")],
            "quality" => vec![(claude, "opus", "high"), (codex, astra, "high")],
            _ => vec![],
        } {
            assert_eq!(
                engines[engine]["policy"][id]["effortFloor"], floor,
                "{goal}/{id} effortFloor"
            );
        }
        for key in ["auto", "quota"] {
            assert_eq!(engines[open_code][key], json!([]));
        }
        for key in ["tiers", "policy"] {
            assert_eq!(engines[open_code][key], json!({}));
        }
        let choices = &routes["coordinatorModels"];
        assert_eq!(
            each(choices)
                .map(|row| row["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            coordinator_order
        );
        assert_eq!(candidate["user_defaults"]["coordinator"]["effort"], effort);
        for row in each(choices) {
            assert!(!row["tiers"].to_string().contains("\"max\":\"max\""));
        }
        for (kind, (primary, backup)) in [
            "implementation",
            "review",
            "planning",
            "design",
            "investigation",
        ]
        .into_iter()
        .zip(owners)
        {
            assert_eq!(work[kind]["primary"]["model"], primary, "{goal}/{kind}");
            assert_eq!(work[kind]["backup"]["model"], backup, "{goal}/{kind}");
        }
        let expected = match goal {
            "saving" => [
                (terra, "sonnet"),
                (terra, "sonnet"),
                (terra, "sonnet"),
                (terra, sol),
                (terra, sol),
                (terra, sol),
                (terra, sol),
                (luna, "haiku"),
                ("sonnet", sol),
                (sol, terra),
                (terra, sol),
                (sol, terra),
                (terra, sol),
                (sol, terra),
            ],
            "balanced" => [
                (sol, "sonnet"),
                (sol, "sonnet"),
                (sol, "sonnet"),
                ("opus", astra),
                (sol, terra),
                (sol, terra),
                (sol, terra),
                ("haiku", luna),
                ("sonnet", sol),
                ("opus", astra),
                ("opus", astra),
                ("sonnet", sol),
                ("sonnet", sol),
                ("opus", astra),
            ],
            _ => [
                (sol, astra),
                (sol, astra),
                (sol, astra),
                (astra, "opus"),
                (sol, astra),
                (sol, astra),
                (sol, astra),
                (sol, "sonnet"),
                ("opus", "sonnet"),
                (astra, "opus"),
                (sol, astra),
                ("opus", astra),
                (sol, astra),
                ("opus", astra),
            ],
        };
        for (kind, (expected_primary, expected_backup)) in preset::WORK.into_iter().zip(expected) {
            let primary = &work[kind]["primary"];
            assert_eq!(primary["model"], expected_primary, "{goal}/{kind} primary");
            assert_eq!(
                work[kind]["backup"]["model"], expected_backup,
                "{goal}/{kind} backup"
            );
            let backup = &work[kind]["backup"];
            assert_ne!(primary, backup);
            for model in [primary, backup] {
                assert!(each(
                    &engines[model["engine"].as_str().unwrap()]["policy"]
                        [model["model"].as_str().unwrap()]["preferredFor"]
                )
                .any(|k| k == kind));
            }
            let condition = format!(
                "{kind}={}/{}",
                primary["engine"].as_str().unwrap(),
                primary["model"].as_str().unwrap()
            );
            assert!(engines[backup["engine"].as_str().unwrap()]["policy"]
                [backup["model"].as_str().unwrap()]["preferredWhen"]
                .as_str()
                .unwrap()
                .contains(&condition));
        }
        if goal == "quality" {
            // Manual-only models get no tiers, policy or quota from the generator.
            for (engine, id) in [(codex, terra), (codex, luna), (claude, "haiku")] {
                assert!(engines[engine]["tiers"].get(id).is_none(), "{id} tiers");
                assert!(engines[engine]["policy"].get(id).is_none(), "{id} policy");
            }
        } else {
            assert_eq!(engines[codex]["tiers"][terra], json!(["standard"]));
            assert_eq!(
                engines[claude]["tiers"]["haiku"],
                json!(["standard", "light"])
            );
            assert_eq!(engines[codex]["policy"][luna]["maxEffort"], "medium");
        }
        let primary_policy = &engines[codex]["policy"][sol];
        assert_eq!(primary_policy["effortFloor"], "low");
        assert_eq!(
            primary_policy["maxEffort"],
            match goal {
                "saving" => "medium",
                "balanced" => "high",
                _ => "xhigh",
            }
        );
        if goal == "saving" {
            assert!(engines[claude]["policy"].get("opus").is_none());
            assert!(engines[codex]["policy"].get(astra).is_none());
        } else {
            assert_eq!(
                engines[claude]["tiers"]["opus"],
                json!(["flagship", "deep", "standard"])
            );
            assert_eq!(
                engines[codex]["policy"][astra]["tierEfforts"]["flagship"],
                if goal == "balanced" {
                    json!({"min":"medium","max":"high"})
                } else {
                    json!({"min":"high","max":"max"})
                }
            );
        }
        if goal == "quality" {
            // The effective policy allows `max` only on the flagship tier; the
            // generated profile has no per-work-kind effort field.
            for (engine, id) in [(claude, "opus"), (codex, astra)] {
                assert_eq!(engines[engine]["policy"][id]["maxEffort"], "max");
                assert_eq!(
                    engines[engine]["policy"][id]["tierEfforts"]["flagship"]["max"],
                    "max"
                );
                for tier in ["deep", "standard"] {
                    assert_ne!(
                        engines[engine]["policy"][id]["tierEfforts"][tier]["max"], "max",
                        "{goal}/{id}/{tier}"
                    );
                }
            }
        }
        let windows = |engine| {
            each(&engines[engine]["quota"])
                .map(|w| (w["window"].as_str().unwrap(), w["models"].clone()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let mut claude_windows = std::collections::BTreeMap::from([
            ("seven_day", json!(claude_auto)),
            ("seven_day_sonnet", json!(["sonnet"])),
        ]);
        // A window exists only for a family that is an automatic member.
        if goal != "quality" {
            claude_windows.insert("seven_day_haiku", json!(["haiku"]));
        }
        if goal != "saving" {
            claude_windows.insert("seven_day_opus", json!(["opus"]));
        }
        assert_eq!(windows(claude), claude_windows);
        let owned = |engine| {
            windows(engine)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<std::collections::BTreeMap<String, Value>>()
        };
        membership.insert(
            goal,
            (owned(claude), owned(codex), candidate["routing"].clone()),
        );
        assert_eq!(
            windows(codex),
            std::collections::BTreeMap::from([
                ("primary", json!(codex_auto)),
                ("secondary", json!(codex_auto)),
            ])
        );
        assert_eq!(candidate["mcp_policy"], current["mcp_policy"]);
        assert_eq!(
            candidate["model_availability"],
            current["model_availability"]
        );
        let preview = f
            .act(json!({"action":"start","goal":goal,"models":models,
            "target":{"kind":"saved_profile","name":"comparison"}}))
            .unwrap();
        let sections = &preview["preview"]["sections"];
        for name in ["routing", "user_defaults"] {
            assert_eq!(
                section(sections, name)["disposition"],
                "changed",
                "{goal}/{name}"
            );
        }
        assert_eq!(section(sections, "mcp_policy")["disposition"], "unchanged");
        // The fixture's two subscription connections start at 4 slots; Quality's
        // cap is also 4 and never raises an existing limit.
        let limits = section(sections, "connection_limits");
        let slots = if goal == "quality" { 0 } else { 2 };
        assert_eq!(limits["active"]["count"], slots, "{goal}");
        assert_eq!(
            limits["disposition"],
            if slots == 0 { "unchanged" } else { "changed" },
            "{goal}"
        );
        let cap = match goal {
            "saving" => 1,
            "balanced" => 2,
            _ => 4,
        };
        for row in each(&limits["active"]["slots"]) {
            assert_eq!(row["before"], 4, "{goal}");
            assert_eq!(row["after"], cap, "{goal}");
        }
        assert!(each(&preview["preview"]["reasons"])
            .any(|reason| reason.as_str().unwrap().contains("not applicable")));
        for name in ["model_availability", "auxiliary_models"] {
            assert_eq!(
                section(sections, name)["disposition"],
                "global_only_not_saved"
            );
        }
    }
    // Balanced and Quality first differ in automatic membership and in the quota
    // windows derived from it, not only in order, primaries or effort.
    let auto_of = |goal: &str| {
        let routing = &membership[goal].2;
        [claude, codex]
            .into_iter()
            .flat_map(|e| {
                each(&routing["engines"][e]["auto"])
                    .map(move |m| format!("{e}/{}", m.as_str().unwrap()))
                    .collect::<Vec<_>>()
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let (balanced, quality) = (auto_of("balanced"), auto_of("quality"));
    assert_eq!(
        balanced.difference(&quality).cloned().collect::<Vec<_>>(),
        [
            "claude-agent-acp/haiku",
            "codex-acp/gpt-6-luna",
            "codex-acp/gpt-6.1-terra"
        ]
    );
    assert!(quality.is_subset(&balanced));
    assert!(membership["balanced"].0.contains_key("seven_day_haiku"));
    assert!(!membership["quality"].0.contains_key("seven_day_haiku"));
    assert_ne!(membership["balanced"].1, membership["quality"].1);
    let open = selected.iter().find(|p| p.0 == "opencode").unwrap();
    let (opt, work) = preset::compile(
        &view,
        &current,
        &selected,
        &[open.clone()],
        "balanced",
        &Value::Null,
        &Value::Null,
    )
    .unwrap();
    assert_eq!(
        opt["routing"]["engines"]["opencode"]["auto"],
        json!(["openkodo/demo"])
    );
    assert_eq!(work["investigation"]["backup"]["engine"], "opencode");
    assert_auxiliary_in_pool(&opt, "balanced with OpenCode opt-in");
    // Quality first with a strong pool leaves the opted-in OpenCode model
    // manual-only: no automatic membership, levels, tasks or quota.
    let target = json!({"kind":"saved_profile","name":"comparison"});
    let (quality_config, _) = preset::compile(
        &view,
        &current,
        &selected,
        &[open.clone()],
        "quality",
        &Value::Null,
        &Value::Null,
    )
    .unwrap();
    assert_eq!(
        quality_config["routing"]["providers"],
        json!([claude, codex])
    );
    assert_auxiliary_in_pool(&quality_config, "quality with OpenCode opt-in");
    assert_eq!(
        quality_config["auxiliary_models"]["commit"]["model"],
        "gpt-6.2-sol"
    );
    for key in ["auto", "quota"] {
        assert_eq!(
            quality_config["routing"]["engines"][open_code][key],
            json!([])
        );
    }
    for key in ["tiers", "policy"] {
        assert_eq!(
            quality_config["routing"]["engines"][open_code][key],
            json!({})
        );
    }
    // The preview shows the compiled membership, not the requested opt-in.
    let balanced_preview = f
        .act(json!({"action":"start","goal":"balanced","models":models,
            "automationModels":[{"engine":open_code,"id":"openkodo/demo"}],"target":target}))
        .unwrap();
    assert_eq!(
        balanced_preview["preview"]["automationModels"],
        json!([{"engine":open_code,"id":"openkodo/demo"}])
    );
    assert_eq!(
        balanced_preview["preview"]["manualOnlyAutomationModels"],
        json!([])
    );
    let quality_preview = f
        .act(json!({"action":"start","goal":"quality","models":models,
            "automationModels":[{"engine":open_code,"id":"openkodo/demo"}],"target":target}))
        .unwrap();
    assert_eq!(quality_preview["preview"]["automationModels"], json!([]));
    assert_eq!(
        quality_preview["preview"]["manualOnlyAutomationModels"],
        json!([{"engine":open_code,"id":"openkodo/demo"}])
    );
    assert!(each(&quality_preview["preview"]["reasons"])
        .any(|reason| reason.as_str().unwrap().contains("left manual-only")));
    // The requested opt-in stays on the chat for regeneration.
    assert_eq!(
        f.act(json!({"action":"history"})).unwrap()["chat"]["automationModels"],
        json!([{"engine":open_code,"id":"openkodo/demo"}])
    );
    // With no opt-in (an empty explicit list clears the remembered request) the
    // OpenCode model stays manual-only by default.
    let plain_preview = f
        .act(json!({"action":"start","goal":"quality","models":models,
            "automationModels":[],"target":target}))
        .unwrap();
    assert_eq!(plain_preview["preview"]["automationModels"], json!([]));
    assert_eq!(
        plain_preview["preview"]["manualOnlyAutomationModels"],
        json!([])
    );
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":models,
        "automationModels":[{"engine":"codex-acp","id":"gpt-6.2-sol"}]}))
            .unwrap_err()
            .code,
        "invalid_automation_opt_in"
    );
    assert_eq!(f.act(json!({"action":"start","goal":"saving","models":[{"engine":"opencode","id":"openkodo/demo"}]}))
        .unwrap_err().code,"insufficient_coordinator_models");
}

/// A passive observation with only Claude's shared weekly window must not collapse
/// the saved reference's separate family quotas into one aggregate mapping.
#[test]
fn preset_keeps_reference_family_quotas_under_an_aggregate_only_observation() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    let profiles_path = owner.join("routing-profiles.json");
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(
        &f.config,
        &json!({"action":"profile","verb":"create","name":"infinity",
            "expected_revision":view["tokens"]["routing_profiles"],
            "expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap();
    let family_quota = json!({
        "claude-agent-acp":[
            {"window":"seven_day","models":["opus","sonnet","haiku"]},
            {"window":"seven_day_opus","models":["opus"]},
            {"window":"seven_day_sonnet","models":["sonnet","claude-sonnet-5"]},
            {"window":"seven_day_haiku","models":["haiku"]},
            {"window":"seven_day_fable","models":["fable"]}
        ]
    });
    saved["profiles"]["infinity"]["settings"]["routing"]["quota_windows"] = family_quota.clone();
    f.write_private(&profiles_path, &saved);
    let reference_bytes = std::fs::read(&profiles_path).unwrap();
    // The passive provider view carries only the shared Claude weekly window.
    let claude = "claude-agent-acp";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = config_read::environment(&f.config).unwrap().state;
    f.write_private(
        &state.join("cortex/quota/cn_000000000000.json"),
        &json!({"seven_day":{"used":12.5,"resets_at":(now + 86_400) as f64,"window_minutes":10_080}}),
    );
    let observed = config_read::read_passive(&f.config).unwrap();
    assert_eq!(
        each(&observed["config"]["quotaObserved"][claude])
            .map(|r| r["window"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["seven_day"]
    );
    let current = f.owner_checks(None).surface_values(&observed);
    let selected = selection_param(&observed, &json!({"models":models}))
        .unwrap()
        .unwrap();
    let quota = |candidate: &Value, engine: &str| {
        each(&candidate["routing"]["engines"][engine]["quota"])
            .map(|w| {
                (
                    w["window"].as_str().unwrap().to_owned(),
                    w["models"].clone(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let expect = |rows: Vec<(&str, Vec<&str>)>| {
        rows.into_iter()
            .map(|(window, members)| (window.to_owned(), json!(members)))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    // Spend first leaves Opus manual-only, so only the sonnet and haiku family
    // windows apply; the obsolete fable window is never resurrected.
    let (saving, _) = preset::compile(
        &observed,
        &current,
        &selected,
        &[],
        "saving",
        &Value::Null,
        &family_quota,
    )
    .unwrap();
    assert_eq!(
        quota(&saving, claude),
        expect(vec![
            ("seven_day", vec!["haiku", "sonnet"]),
            ("seven_day_haiku", vec!["haiku"]),
            ("seven_day_sonnet", vec!["sonnet"]),
        ])
    );
    assert_eq!(quota(&saving, "codex-acp"), expect(vec![]));
    // Balanced keeps every automatic family.
    let (balanced, _) = preset::compile(
        &observed,
        &current,
        &selected,
        &[],
        "balanced",
        &Value::Null,
        &family_quota,
    )
    .unwrap();
    assert_eq!(
        quota(&balanced, claude),
        expect(vec![
            ("seven_day", vec!["haiku", "opus", "sonnet"]),
            ("seven_day_haiku", vec!["haiku"]),
            ("seven_day_opus", vec!["opus"]),
            ("seven_day_sonnet", vec!["sonnet"]),
        ])
    );
    assert_eq!(quota(&balanced, "codex-acp"), expect(vec![]));
    // Quality first leaves haiku manual-only, so it gets no haiku window.
    let (quality, _) = preset::compile(
        &observed,
        &current,
        &selected,
        &[],
        "quality",
        &Value::Null,
        &family_quota,
    )
    .unwrap();
    assert_eq!(
        quota(&quality, claude),
        expect(vec![
            ("seven_day", vec!["opus", "sonnet"]),
            ("seven_day_opus", vec!["opus"]),
            ("seven_day_sonnet", vec!["sonnet"]),
        ])
    );
    assert_eq!(quota(&quality, "codex-acp"), expect(vec![]));
    // Compare uses the same rules, writes no profile or pending card, and leaves
    // the reference bytes untouched.
    let routing_before = std::fs::read(owner.join("routing.json")).unwrap();
    let compared = f
        .act(json!({"action":"compare","goal":"balanced","models":models,
            "target":{"kind":"saved_profile","name":"balance"}}))
        .unwrap();
    assert_eq!(compared["comparison"]["goal"], "balanced");
    assert_eq!(compared["comparison"]["models"], pairs_json(&selected));
    assert!(compared["comparison"].get("id").is_none());
    assert_eq!(std::fs::read(&profiles_path).unwrap(), reference_bytes);
    assert_eq!(
        std::fs::read(owner.join("routing.json")).unwrap(),
        routing_before
    );
    assert!(f.act(json!({"action":"history"})).unwrap()["chat"]["preview"].is_null());
    // Every goal compares and stages with the same reference rules; the staged
    // projection is the comparison minus its identity. Confirm recomputes and
    // keeps the exact family windows in the saved profile.
    let mut applied = Value::Null;
    for goal in ["saving", "balanced", "quality"] {
        let target = json!({"kind":"saved_profile","name":format!("{goal}-profile")});
        let compared = f
            .act(json!({"action":"compare","goal":goal,"models":models,"target":target}))
            .unwrap();
        assert_eq!(compared["comparison"]["reference"], "present", "{goal}");
        assert_eq!(
            compared["comparison"]["sections"].as_array().unwrap().len(),
            6,
            "{goal}"
        );
        let staged = f
            .act(json!({"action":"start","goal":goal,"models":models,"target":target}))
            .unwrap();
        let mut shown = staged["preview"].clone();
        shown.as_object_mut().unwrap().remove("id");
        assert_eq!(
            compared["comparison"], shown,
            "{goal}: compare and staged differ"
        );
        if goal == "balanced" {
            applied = f
                .act(json!({"action":"confirm","previewId":staged["preview"]["id"]}))
                .unwrap();
        }
    }
    assert_eq!(applied["applied"]["profile"]["kind"], "created_inactive");
    let after: Value = serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap();
    assert_eq!(
        after["profiles"]["infinity"]["settings"]["routing"]["quota_windows"],
        family_quota
    );
    assert_eq!(
        after["profiles"]["balanced-profile"]["settings"]["routing"]["quota_windows"],
        json!({"claude-agent-acp":[
            {"window":"seven_day","models":["haiku","opus","sonnet"]},
            {"window":"seven_day_haiku","models":["haiku"]},
            {"window":"seven_day_opus","models":["opus"]},
            {"window":"seven_day_sonnet","models":["sonnet"]}
        ]})
    );
    assert!(!after["profiles"]["balanced-profile"]
        .to_string()
        .contains("fable"));
}

/// The three corrected goals land on their own exact pre-existing inactive names:
/// the aggregate-only Claude observation keeps the saved reference's separate
/// family windows, a readable comparison writes nothing, and Confirm replaces only
/// the intended inactive profile. Every seed and readback here is the disposable
/// fixture, never the owner's settings.
#[test]
fn corrected_goals_replace_their_exact_names_with_reference_family_quotas() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    let profiles_path = owner.join("routing-profiles.json");
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(
        &f.config,
        &json!({"action":"profile","verb":"create","name":"infinity",
            "expected_revision":view["tokens"]["routing_profiles"],
            "expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    let family_quota = json!({
        "claude-agent-acp":[
            {"window":"seven_day","models":["opus","sonnet","haiku"]},
            {"window":"seven_day_opus","models":["opus"]},
            {"window":"seven_day_sonnet","models":["sonnet","claude-sonnet-5"]},
            {"window":"seven_day_haiku","models":["haiku"]},
            {"window":"seven_day_fable","models":["fable"]}
        ]
    });
    let mut seeded_doc: Value =
        serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap();
    seeded_doc["profiles"]["infinity"]["settings"]["routing"]["quota_windows"] =
        family_quota.clone();
    f.write_private(&profiles_path, &seeded_doc);
    // The passive provider view carries only Claude's shared weekly window.
    let claude = "claude-agent-acp";
    let codex = "codex-acp";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = config_read::environment(&f.config).unwrap().state;
    f.write_private(
        &state.join("cortex/quota/cn_000000000000.json"),
        &json!({"seven_day":{"used":12.5,"resets_at":(now + 86_400) as f64,"window_minutes":10_080}}),
    );
    let observed = config_read::read_passive(&f.config).unwrap();
    assert_eq!(
        each(&observed["config"]["quotaObserved"][claude])
            .map(|row| row["window"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["seven_day"]
    );
    let machine_files = [
        "routing.json",
        "defaults.json",
        "connections.json",
        "mcp-servers.json",
        "model-availability.json",
        "auxiliary-models.json",
    ];
    let machine_bytes = || machine_files.map(|name| std::fs::read(owner.join(name)).ok());
    let profiles =
        || -> Value { serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap() };
    let stage = |goal: &str, name: &str| {
        f.act(json!({"action":"start","goal":goal,"models":models,
            "target":{"kind":"saved_profile","name":name,"replace":true}}))
            .map(|reply| reply["preview"].clone())
    };
    let compare = |goal: &str, name: &str| {
        f.act(json!({"action":"compare","goal":goal,"models":models,
            "target":{"kind":"saved_profile","name":name,"replace":true}}))
            .map(|reply| reply["comparison"].clone())
    };
    let confirm = |preview: &Value| f.act(json!({"action":"confirm","previewId":preview["id"]}));
    // A distinct pre-existing value per target, created through the production Confirm.
    for (name, seed) in [
        ("economy", "quality"),
        ("balance", "saving"),
        ("quality", "balanced"),
    ] {
        let created = confirm(&stage(seed, name).unwrap()).unwrap();
        assert_eq!(created["applied"]["profile"]["kind"], "created_inactive");
        assert_eq!(created["applied"]["profile"]["name"], name);
        assert_eq!(created["applied"]["profile"]["activated"], false);
    }
    let before_goals = profiles();
    assert_eq!(before_goals["active"], "infinity");
    let infinity = before_goals["profiles"]["infinity"].clone();
    let active = machine_bytes();
    let mut seen: Vec<Value> = Vec::new();
    for name in ["economy", "balance", "quality"] {
        let value = before_goals["profiles"][name]["settings"].clone();
        assert!(
            !seen.contains(&value),
            "{name}: pre-existing value is not distinct"
        );
        seen.push(value);
    }
    let mut report = Vec::new();
    for (goal, name) in [
        ("saving", "economy"),
        ("balanced", "balance"),
        ("quality", "quality"),
    ] {
        let prior = profiles();
        assert_eq!(prior["active"], "infinity", "{goal}: the selection changed");
        assert_eq!(
            prior["profiles"]["infinity"], infinity,
            "{goal}: infinity changed"
        );
        let prior_bytes = std::fs::read(&profiles_path).unwrap();
        // An existing name still needs the explicit replacement choice; the refusal
        // writes no profile and stages nothing.
        let refusal = f
            .act(json!({"action":"start","goal":goal,"models":models,
                "target":{"kind":"saved_profile","name":name}}))
            .unwrap_err();
        assert_eq!(refusal.code, "profile_exists", "{goal}");
        assert_eq!(
            std::fs::read(&profiles_path).unwrap(),
            prior_bytes,
            "{goal}"
        );
        assert_eq!(machine_bytes(), active, "{goal}");
        assert!(f.act(json!({"action":"history"})).unwrap()["chat"]["preview"].is_null());
        let (claude_auto, codex_auto, coordinator, coordinator_engine, effort) = match goal {
            "saving" => (
                json!(["haiku", "sonnet"]),
                json!(["gpt-6-luna", "gpt-6.1-terra", "gpt-6.2-sol"]),
                "gpt-6.1-terra",
                codex,
                "medium",
            ),
            "balanced" => (
                json!(["haiku", "opus", "sonnet"]),
                json!([
                    "gpt-6-luna",
                    "gpt-6.1-terra",
                    "gpt-6.2-astra",
                    "gpt-6.2-sol"
                ]),
                "opus",
                claude,
                "medium",
            ),
            _ => (
                json!(["opus", "sonnet"]),
                json!(["gpt-6.2-astra", "gpt-6.2-sol"]),
                "gpt-6.2-astra",
                codex,
                "high",
            ),
        };
        // A comparison reports the same proposal and writes no settings or profile.
        let comparison = compare(goal, name).unwrap();
        assert_eq!(
            std::fs::read(&profiles_path).unwrap(),
            prior_bytes,
            "{goal}: compare wrote profiles"
        );
        assert_eq!(
            machine_bytes(),
            active,
            "{goal}: compare wrote machine settings"
        );
        assert!(
            comparison.get("id").is_none(),
            "{goal}: a comparison has no preview identity"
        );
        assert_eq!(comparison["reference"], "present", "{goal}");
        assert_eq!(
            comparison["sections"].as_array().unwrap().len(),
            6,
            "{goal}"
        );
        assert_eq!(comparison["target"]["replace"], true, "{goal}");
        assert_eq!(comparison["automationModels"], json!([]), "{goal}");
        assert_eq!(
            comparison["manualOnlyAutomationModels"],
            json!([]),
            "{goal}"
        );
        assert!(f.act(json!({"action":"history"})).unwrap()["chat"]["preview"].is_null());
        let section = |name: &str| {
            each(&comparison["sections"])
                .find(|row| row["section"] == name)
                .unwrap()
        };
        assert_eq!(
            section("routing")["infinity"]["status"],
            "compared",
            "{goal}"
        );
        assert!(
            each(&section("routing")["infinity"]["sections"]).any(|row| {
                row["section"] == "quota_windows" && row["count"].as_u64().unwrap() > 0
            }),
            "{goal}: the reference family quotas were not compared"
        );
        assert_eq!(
            section("user_defaults")["infinity"]["status"],
            "compared",
            "{goal}"
        );
        assert_eq!(section("mcp_policy")["disposition"], "unchanged", "{goal}");
        assert_eq!(
            section("mcp_policy")["infinity"]["status"],
            "compared",
            "{goal}"
        );
        let limits = section("connection_limits");
        assert_eq!(limits["infinity"]["status"], "compared", "{goal}");
        assert_eq!(
            limits["infinity"]["count"],
            if goal == "quality" { 0 } else { 2 },
            "{goal}: reference limits"
        );
        for whole in ["model_availability", "auxiliary_models"] {
            assert_eq!(
                section(whole)["disposition"],
                "global_only_not_saved",
                "{goal}/{whole}"
            );
            assert_eq!(
                section(whole)["infinity"]["status"],
                "global_only",
                "{goal}/{whole}"
            );
        }
        // The staged preview is that comparison plus its own preview identity.
        let staged = stage(goal, name).unwrap();
        assert_eq!(
            std::fs::read(&profiles_path).unwrap(),
            prior_bytes,
            "{goal}: staging wrote profiles"
        );
        assert_eq!(
            machine_bytes(),
            active,
            "{goal}: staging wrote machine settings"
        );
        let mut shown = staged.clone();
        shown.as_object_mut().unwrap().remove("id");
        assert_eq!(comparison, shown, "{goal}: compare and staged differ");
        // Confirm exactly that preview, then read the saved profile back from disk.
        let applied = confirm(&staged).unwrap();
        assert_eq!(applied["applied"]["profile"]["kind"], "replaced", "{goal}");
        assert_eq!(applied["applied"]["profile"]["name"], name, "{goal}");
        assert_eq!(applied["applied"]["profile"]["activated"], false, "{goal}");
        let after = profiles();
        assert_eq!(after["active"], "infinity", "{goal}: the selection changed");
        assert_eq!(
            after["profiles"]["infinity"], infinity,
            "{goal}: infinity changed"
        );
        assert_eq!(machine_bytes(), active, "{goal}: active settings changed");
        let settings = &after["profiles"][name]["settings"];
        assert_ne!(
            settings, &prior["profiles"][name]["settings"],
            "{goal}: the target was not replaced"
        );
        let routing = &settings["routing"];
        assert_eq!(
            routing["providers"],
            json!([claude, codex]),
            "{goal}: providers"
        );
        assert_eq!(
            routing["models"].get("opencode"),
            None,
            "{goal}: OpenCode gained automation"
        );
        assert_eq!(
            routing["enabled"]["opencode"],
            json!(["openkodo/demo"]),
            "{goal}: manual-only models stay enabled"
        );
        assert_eq!(
            routing["models"][claude]["auto"], claude_auto,
            "{goal}: Claude auto"
        );
        assert_eq!(
            routing["models"][codex]["auto"], codex_auto,
            "{goal}: Codex auto"
        );
        // Separate applicable Claude family windows: exact members and exclusions.
        let windows = |engine: &str| {
            each(&routing["quota_windows"][engine])
                .map(|row| {
                    (
                        row["window"].as_str().unwrap().to_owned(),
                        row["models"].clone(),
                    )
                })
                .collect::<std::collections::BTreeMap<String, Value>>()
        };
        let expected_windows: Vec<(&str, Vec<&str>)> = match goal {
            "saving" => vec![
                ("seven_day", vec!["haiku", "sonnet"]),
                ("seven_day_haiku", vec!["haiku"]),
                ("seven_day_sonnet", vec!["sonnet"]),
            ],
            "balanced" => vec![
                ("seven_day", vec!["haiku", "opus", "sonnet"]),
                ("seven_day_haiku", vec!["haiku"]),
                ("seven_day_opus", vec!["opus"]),
                ("seven_day_sonnet", vec!["sonnet"]),
            ],
            _ => vec![
                ("seven_day", vec!["opus", "sonnet"]),
                ("seven_day_opus", vec!["opus"]),
                ("seven_day_sonnet", vec!["sonnet"]),
            ],
        };
        assert_eq!(
            windows(claude),
            expected_windows
                .into_iter()
                .map(|(window, members)| (window.to_owned(), json!(members)))
                .collect::<std::collections::BTreeMap<_, _>>(),
            "{goal}: Claude family windows"
        );
        assert!(
            windows(codex).is_empty(),
            "{goal}: unexpected Codex windows"
        );
        assert_eq!(
            windows(claude).contains_key("seven_day_opus"),
            goal != "saving",
            "{goal}: Opus window"
        );
        assert_eq!(
            windows(claude).contains_key("seven_day_haiku"),
            goal != "quality",
            "{goal}: Haiku window"
        );
        for stale in ["fable", "claude-sonnet-5"] {
            assert!(
                !settings.to_string().contains(stale),
                "{goal}: resurrected {stale}"
            );
        }
        let tiers: Vec<(&str, &str, Value)> = match goal {
            "saving" => vec![
                (claude, "haiku", json!(["standard", "light"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (codex, "gpt-6-luna", json!(["standard", "light"])),
                (codex, "gpt-6.1-terra", json!("standard")),
                (codex, "gpt-6.2-sol", json!(["deep", "standard"])),
            ],
            "balanced" => vec![
                (claude, "haiku", json!(["standard", "light"])),
                (claude, "opus", json!(["flagship", "deep", "standard"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (codex, "gpt-6-luna", json!(["standard", "light"])),
                (codex, "gpt-6.1-terra", json!("standard")),
                (
                    codex,
                    "gpt-6.2-astra",
                    json!(["flagship", "deep", "standard"]),
                ),
                (codex, "gpt-6.2-sol", json!(["deep", "standard"])),
            ],
            _ => vec![
                (claude, "opus", json!(["flagship", "deep", "standard"])),
                (claude, "sonnet", json!(["deep", "standard"])),
                (
                    codex,
                    "gpt-6.2-astra",
                    json!(["flagship", "deep", "standard"]),
                ),
                (codex, "gpt-6.2-sol", json!(["deep", "standard"])),
            ],
        };
        for (engine, id, value) in tiers {
            assert_eq!(
                routing["models"][engine]["tiers"][id], value,
                "{goal}/{id} tiers"
            );
        }
        let efforts: Vec<(&str, &str, &str, &str)> = match goal {
            "saving" => vec![
                (claude, "haiku", "low", "medium"),
                (claude, "sonnet", "low", "medium"),
                (codex, "gpt-6-luna", "low", "medium"),
                (codex, "gpt-6.1-terra", "low", "medium"),
                (codex, "gpt-6.2-sol", "low", "medium"),
            ],
            "balanced" => vec![
                (claude, "haiku", "low", "medium"),
                (claude, "opus", "medium", "high"),
                (claude, "sonnet", "low", "high"),
                (codex, "gpt-6-luna", "low", "medium"),
                (codex, "gpt-6.1-terra", "low", "high"),
                (codex, "gpt-6.2-astra", "medium", "high"),
                (codex, "gpt-6.2-sol", "low", "high"),
            ],
            _ => vec![
                (claude, "opus", "high", "max"),
                (claude, "sonnet", "low", "xhigh"),
                (codex, "gpt-6.2-astra", "high", "max"),
                (codex, "gpt-6.2-sol", "low", "xhigh"),
            ],
        };
        for (engine, id, floor, maximum) in efforts {
            let policy = &routing["models"][engine]["policy"][id];
            assert_eq!(policy["effort_floor"], floor, "{goal}/{id} floor");
            assert_eq!(policy["max_effort"], maximum, "{goal}/{id} max");
            let flagship = goal == "quality" && matches!(id, "opus" | "gpt-6.2-astra");
            assert_eq!(
                policy["max_effort"] == "max",
                flagship,
                "{goal}/{id}: max only on a flagship"
            );
            if flagship {
                assert_eq!(
                    policy["tier_efforts"]["flagship"]["max"], "max",
                    "{goal}/{id}"
                );
                for lower in ["deep", "standard"] {
                    assert_ne!(
                        policy["tier_efforts"][lower]["max"], "max",
                        "{goal}/{id}/{lower}"
                    );
                }
            }
        }
        let defaults = &settings["user_defaults"]["defaults"];
        assert_eq!(
            defaults["coordinator"]["engine"], coordinator_engine,
            "{goal}"
        );
        assert_eq!(defaults["coordinator"]["model"], coordinator, "{goal}");
        assert_eq!(
            defaults["coordinator"]["parameters"]["thought_level"], effort,
            "{goal}: coordinator effort"
        );
        assert_eq!(
            staged["coordinator"]["engine"], coordinator_engine,
            "{goal}"
        );
        assert_eq!(staged["coordinator"]["model"], coordinator, "{goal}");
        assert_eq!(staged["coordinator"]["effort"], effort, "{goal}");
        let coordinators = routing["coordinator_models"].as_array().unwrap();
        let expected_coordinators: Vec<&str> = match goal {
            "saving" => vec!["gpt-6.1-terra", "gpt-6.2-sol"],
            "balanced" => vec!["opus", "gpt-6.2-sol", "gpt-6.2-astra", "sonnet"],
            _ => vec!["gpt-6.2-astra", "opus", "gpt-6.2-sol", "sonnet"],
        };
        assert_eq!(
            coordinators
                .iter()
                .map(|row| row["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected_coordinators,
            "{goal}: coordinator models"
        );
        assert_eq!(coordinators[0]["engine"], coordinator_engine, "{goal}");
        assert_eq!(coordinators[0]["model"], coordinator, "{goal}");
        for row in coordinators {
            let engine = row["engine"].as_str().unwrap();
            assert!(
                each(&routing["models"][engine]["auto"]).any(|m| m == &row["model"]),
                "{goal}: coordinator outside the automatic pool"
            );
            assert!(
                !row["tiers"].to_string().contains("\"max\":\"max\""),
                "{goal}: coordinator advertises max"
            );
        }
        // The effective role intent: Codex implements, Claude reviews, a flagship
        // designs, and an implementation backup is a preferred_when condition.
        let work = &staged["work"];
        let choice = |kind: &str| {
            (
                work[kind]["primary"]["engine"].as_str().unwrap().to_owned(),
                work[kind]["primary"]["model"].as_str().unwrap().to_owned(),
                work[kind]["backup"]["engine"].as_str().unwrap().to_owned(),
                work[kind]["backup"]["model"].as_str().unwrap().to_owned(),
            )
        };
        let roles: Vec<(&str, (&str, &str, &str, &str))> = match goal {
            "saving" => vec![
                ("implementation", (codex, "gpt-6.1-terra", claude, "sonnet")),
                ("review", (claude, "sonnet", codex, "gpt-6.2-sol")),
                ("design", (codex, "gpt-6.2-sol", codex, "gpt-6.1-terra")),
                ("investigation", (codex, "gpt-6-luna", claude, "haiku")),
            ],
            "balanced" => vec![
                ("implementation", (codex, "gpt-6.2-sol", claude, "sonnet")),
                ("review", (claude, "sonnet", codex, "gpt-6.2-sol")),
                ("design", (claude, "opus", codex, "gpt-6.2-astra")),
                ("investigation", (claude, "haiku", codex, "gpt-6-luna")),
            ],
            _ => vec![
                (
                    "implementation",
                    (codex, "gpt-6.2-sol", codex, "gpt-6.2-astra"),
                ),
                ("review", (claude, "opus", claude, "sonnet")),
                ("design", (codex, "gpt-6.2-astra", claude, "opus")),
                ("investigation", (codex, "gpt-6.2-sol", claude, "sonnet")),
            ],
        };
        for (kind, expected) in roles {
            assert_eq!(
                choice(kind),
                (
                    expected.0.to_owned(),
                    expected.1.to_owned(),
                    expected.2.to_owned(),
                    expected.3.to_owned()
                ),
                "{goal}/{kind}"
            );
        }
        let implementation = choice("implementation");
        assert_eq!(implementation.0, codex, "{goal}: implementation is Codex");
        assert_eq!(choice("review").0, claude, "{goal}: review is Claude");
        assert!(
            work["implementation"]["backupCondition"]
                .as_str()
                .unwrap()
                .contains("unavailable"),
            "{goal}: implementation backup condition"
        );
        for kind in preset::WORK {
            let (primary_engine, primary_model, backup_engine, backup_model) = choice(kind);
            let primary = &routing["models"][&primary_engine]["policy"][&primary_model];
            let backup = &routing["models"][&backup_engine]["policy"][&backup_model];
            assert!(
                each(&primary["preferred_for"]).any(|known| known == kind),
                "{goal}/{kind}: primary has no preferred_for"
            );
            let condition = format!("{kind}={primary_engine}/{primary_model}");
            let preferred_when = backup["preferred_when"].as_str().unwrap();
            assert!(
                preferred_when.starts_with("cortex-backup:"),
                "{goal}/{kind}: backup is an equal preference"
            );
            assert!(
                preferred_when.contains(&condition),
                "{goal}/{kind}: backup condition {preferred_when}"
            );
            assert_ne!(
                (&primary_engine, &primary_model),
                (&backup_engine, &backup_model),
                "{goal}/{kind}"
            );
        }
        // Limits follow the goal only on the subscription providers' connections.
        let cap = match goal {
            "saving" => 1,
            "balanced" => 2,
            _ => 4,
        };
        for connection in ["cn_000000000000", "cn_000000000001"] {
            assert_eq!(
                settings["connections"][connection]["max_concurrent_sessions"], cap,
                "{goal}/{connection}"
            );
        }
        assert_eq!(
            settings["connections"]["cn_000000000002"]["max_concurrent_sessions"], 4,
            "{goal}: a manual-only connection's cap changed"
        );
        for whole in ["model_availability", "auxiliary_models", "mcp_servers"] {
            assert!(
                settings.get(whole).is_none(),
                "{goal}: {whole} is machine-wide and must not be saved"
            );
        }
        // Only the intended inactive target changed.
        let mut prior_map = prior["profiles"].clone();
        let mut after_map = after["profiles"].clone();
        prior_map.as_object_mut().unwrap().remove(name);
        after_map.as_object_mut().unwrap().remove(name);
        assert_eq!(after_map, prior_map, "{goal}: an unrelated profile changed");
        let effort_rows = |engine: &str| {
            routing["models"][engine]["policy"]
                .as_object()
                .map(|policy| {
                    policy
                        .iter()
                        .map(|(id, row)| {
                            (
                                id.clone(),
                                json!({"floor": row["effort_floor"], "max": row["max_effort"]}),
                            )
                        })
                        .collect::<serde_json::Map<_, _>>()
                })
                .unwrap_or_default()
        };
        let compact_sections: Vec<Value> = comparison["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let mut out = json!({
                    "section": row["section"],
                    "disposition": row["disposition"],
                    "active_changed": row["active"]["count"],
                    "reference": row["infinity"]["status"],
                });
                if row["section"] == "routing" {
                    out["reference_rows"] = json!(each(&row["infinity"]["sections"])
                        .map(|r| json!({"section": r["section"], "count": r["count"]}))
                        .collect::<Vec<_>>());
                } else if row["section"] == "connection_limits" {
                    out["reference_count"] = row["infinity"]["count"].clone();
                    out["reference_slots"] = row["infinity"]["slots"].clone();
                } else if row["section"] == "mcp_policy" {
                    out["reference_count"] = row["infinity"]["count"].clone();
                }
                out
            })
            .collect();
        let compact_work: serde_json::Map<String, Value> = preset::WORK
            .into_iter()
            .map(|kind| {
                let (primary_engine, primary_model, backup_engine, backup_model) = choice(kind);
                (
                    kind.to_owned(),
                    json!({
                        "primary": format!("{primary_engine}/{primary_model}"),
                        "backup": format!("{backup_engine}/{backup_model}"),
                        "backupCondition": work[kind]["backupCondition"],
                    }),
                )
            })
            .collect();
        report.push(json!({
            "goal": goal,
            "name": name,
            "saved": {
                "providers": routing["providers"],
                "auto": {
                    "claude-agent-acp": routing["models"][claude]["auto"],
                    "codex-acp": routing["models"][codex]["auto"],
                },
                "tiers": {
                    "claude-agent-acp": routing["models"][claude]["tiers"],
                    "codex-acp": routing["models"][codex]["tiers"],
                },
                "effort": {
                    "claude-agent-acp": effort_rows(claude),
                    "codex-acp": effort_rows(codex),
                },
                "quota_windows": routing["quota_windows"],
                "coordinator_models": routing["coordinator_models"],
                "coordinator": defaults["coordinator"],
                "connections": settings["connections"],
                "work": compact_work,
            },
            "sections": compact_sections,
        }));
    }
    // The executed readback behind the assignment report; captured by cargo test.
    eprintln!(
        "CORRECTED_GOALS_REPORT {}",
        json!({
            "infinity": {
                "routing": infinity["settings"]["routing"],
                "coordinator": infinity["settings"]["user_defaults"]["defaults"]["coordinator"],
                "connections": infinity["settings"]["connections"],
                "sections": infinity["sections"],
            },
            "goals": report,
        })
    );
}

/// A reference family mapping that names no automatic model of that family is
/// not copied and does not silently fall back to one shared window.
#[test]
fn preset_refuses_an_unmappable_reference_family_window() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    let profiles_path = owner.join("routing-profiles.json");
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(
        &f.config,
        &json!({"action":"profile","verb":"create","name":"infinity",
            "expected_revision":view["tokens"]["routing_profiles"],
            "expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&profiles_path).unwrap()).unwrap();
    saved["profiles"]["infinity"]["settings"]["routing"]["quota_windows"] = json!({
        "claude-agent-acp":[
            {"window":"seven_day_opus","models":["sonnet"]},
            {"window":"seven_day_sonnet","models":["sonnet"]},
            {"window":"seven_day_haiku","models":["haiku"]}
        ]
    });
    f.write_private(&profiles_path, &saved);
    let reference_bytes = std::fs::read(&profiles_path).unwrap();
    let error = f
        .act(json!({"action":"compare","goal":"balanced","models":models,
            "target":{"kind":"saved_profile","name":"balance"}}))
        .unwrap_err();
    assert_eq!(error.code, "quota_family_mapping_unavailable");
    assert!(error.message.contains("opus"), "{}", error.message);
    assert_eq!(std::fs::read(&profiles_path).unwrap(), reference_bytes);
    assert!(f.act(json!({"action":"history"})).unwrap()["chat"]["preview"].is_null());
}

#[test]
fn confirmed_routing_uses_the_conditional_implementation_backup() {
    let f = Fixture::new();
    let models = f.inventory();
    let routing = f.root.join("config/cortex/routing.json");
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&routing).unwrap()).unwrap() };
    let before = read();
    let mut invalid = before.clone();
    invalid["tiers"] = json!({"gpt-6.2-sol":"standard"});
    f.write_private(&routing, &invalid);
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":models}))
            .unwrap_err()
            .code,
        "invalid_current_routing"
    );
    assert_eq!(read(), invalid);
    f.write_private(&routing, &before);
    let started = f
        .act(json!({"action":"start","goal":"balanced","models":models}))
        .unwrap();
    let confirmed = f
        .act(json!({"action":"confirm","previewId":started["preview"]["id"]}))
        .unwrap();
    assert_eq!(confirmed["applied"]["changed"], true);
    let env = config_read::environment(&f.config).unwrap();
    let resolver = RouteResolver::load_machine_passive(env).unwrap();
    let choose = |evidence: &cortex_core::routing::Evidence| {
        resolver
            .choose(
                "worker-backend-dev",
                &json!({"work_kind":"implementation_backend"}),
                evidence,
                false,
                None,
            )
            .unwrap()
    };
    let primary = choose(&Default::default());
    assert_eq!(primary.model(), "gpt-6.2-sol");
    let evidence = cortex_core::routing::Evidence {
        unavailable: vec![
            json!({"connection_id":primary.connection(),"model":primary.model(),"reason":"engine_quota_exhausted"}),
        ],
        ..Default::default()
    };
    let backup = choose(&evidence);
    assert_eq!(backup.model(), "sonnet");
    let coordinator = resolver.coordinator().unwrap();
    assert_eq!(coordinator.model(), "opus");
    assert_eq!(coordinator.parameters["thought_level"], "medium");
    assert!(read()["tiers"].is_null());
    let revision = &confirmed["applied"]["revision"];
    f.act(json!({"action":"undo","revisionId":revision}))
        .unwrap();
    assert_eq!(read()["enabled"], before["enabled"]);
    assert_eq!(read()["models"], before["models"]);
}

#[test]
fn model_backed_proposal_has_an_exact_route_separate_from_profile_selection() {
    let f = Fixture::new();
    let all = f.inventory();
    let selected: Vec<_> = each(&all).filter(|m| m["id"] != "opus").cloned().collect();
    let log = seen();
    f.model(log.clone(), |channel| {
        let (error, refused) = call(
            channel,
            "propose_configuration",
            json!({
                "goal":"balanced","mcp_policy":{"servers":{"unregistered":{"network":true}}}
            }),
        );
        assert!(error, "{refused}");
        assert_eq!(refused["code"], "invalid_work_override");
        let (error, result) = call(
            channel,
            "propose_configuration",
            json!({"goal":"balanced",
            "work":{"writing":{"engine":"codex-acp","model":"gpt-6.2-sol"}}}),
        );
        assert!(!error, "{result}");
        assert_eq!(result["work"]["writing"]["primary"]["model"], "gpt-6.2-sol");
        let mcp = each(&result["sections"])
            .find(|s| s["section"] == "mcp_policy")
            .unwrap();
        assert_eq!(mcp["active"]["count"], 1);
        Ok("Preview prepared.".into())
    });
    let owner = f.root.join("config/cortex");
    let registry = owner.join("mcp-servers.json");
    f.write_private(&registry, &json!({"version":1,"servers":{"fixture-server":{
        "command":"/fixture/never-launch","allowed_tools":["read","write"],"read_only_tools":["read"],
        "always_load_tools":["read","write"],"network":false
    }}}));
    let mcp_before = std::fs::read(&registry).unwrap();
    let before = std::fs::read(owner.join("routing.json")).unwrap();
    let want = |id: &str| {
        json!({"action":"send","message":"Use Sol for writing","models":selected,
        "assistantModel":{"engine":"claude-agent-acp","id":id}})
    };
    assert_eq!(
        f.act(want("not-in-catalog")).unwrap_err().code,
        "assistant_explicit_model_unavailable"
    );
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(f.act(json!({"action":"send","message":"test","assistantModel":{"engine":"opencode","id":"openkodo/demo"}})).unwrap_err().code,"invalid_assistant_model");
    let explicit = f.act(want("opus")).unwrap();
    assert_eq!(explicit["entry"]["route"]["model"], "opus");
    let chat = f.settled(&explicit);
    assert_eq!(chat["entry"]["state"], "done", "{chat}");
    assert!(!each(&chat["chat"]["preview"]["models"]).any(|m| m["id"] == "opus"));
    assert_eq!(std::fs::read(owner.join("routing.json")).unwrap(), before);
    assert_eq!(log.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(&registry).unwrap(), mcp_before);
    // Any intervening settings write makes this exact preview stale, even if the
    // selected models are still enabled and still present.
    let view = config_read::read_passive(&f.config).unwrap();
    config_save::save(
        &f.config,
        &json!({"surface":"model_availability","value":rule(),
        "tokens":{"model_availability":view["tokens"]["model_availability"]}}),
    )
    .unwrap();
    assert_eq!(
        f.act(json!({"action":"confirm","previewId":chat["chat"]["preview"]["id"]}))
            .unwrap_err()
            .code,
        "preview_stale"
    );
    assert_eq!(std::fs::read(owner.join("routing.json")).unwrap(), before);
}

#[test]
fn empty_or_redundant_work_overrides_keep_the_distinctness_check() {
    let f = Fixture::new();
    let all = f.inventory();
    let selected: Vec<_> = each(&all)
        .filter(|m| m["id"] == "gpt-6.2-sol" || m["id"] == "openkodo/demo")
        .cloned()
        .collect();
    let opt_in = json!([{"engine":"opencode","id":"openkodo/demo"}]);
    // Sol leads every work kind under both goals, so the plain goal is refused.
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":selected,
            "automationModels":opt_in}))
            .unwrap_err()
            .code,
        "presets_not_distinct"
    );
    let log = seen();
    f.model(log.clone(), |channel| {
        // Omitted, empty and redundant (already the base primary) overrides are the base preset.
        for args in [
            json!({"goal":"balanced"}),
            json!({"goal":"balanced","work":null}),
            json!({"goal":"balanced","work":{}}),
            json!({"goal":"balanced",
                "work":{"writing":{"engine":"codex-acp","model":"gpt-6.2-sol"}}}),
        ] {
            let (error, refused) = call(channel, "propose_configuration", args.clone());
            assert!(error, "{args}: {refused}");
            assert_eq!(refused["code"], "presets_not_distinct", "{args}");
        }
        Ok("No preview.".into())
    });
    let sent = f
        .act(
            json!({"action":"send","message":"Balanced please","models":selected,
            "automationModels":opt_in,"assistantModel":{"engine":"claude-agent-acp","id":"opus"}}),
        )
        .unwrap();
    let chat = f.settled(&sent);
    assert_eq!(chat["entry"]["state"], "done", "{chat}");
    assert!(chat["chat"]["preview"].is_null(), "{chat}");
}

fn owner_call(owner: &Toolbox, name: &str, arguments: Value) -> (bool, Value) {
    let result = match name {
        "apply_configuration" => owner.apply(&arguments),
        "validate_configuration" => owner.validate(&arguments),
        _ => owner.call(name, &arguments),
    };
    match result {
        Ok(v) => (false, scrub(&v)),
        Err((code, reason)) => (true, json!({"code":code,"reason":reason})),
    }
}
fn seen() -> Arc<Mutex<Vec<(Strategy, String, String)>>> {
    Default::default()
}
fn rule() -> Value {
    json!({"rules":[{"scope":"provider","target":"codex-acp","maxSlots":2}]})
}

#[test]
fn custom_messages_use_the_remembered_auto_strategy() {
    for (goal, strategy) in [
        ("saving", Strategy::Fast),
        ("balanced", Strategy::Balanced),
        ("quality", Strategy::Quality),
    ] {
        let f = Fixture::new();
        let log = seen();
        f.model(log.clone(), |_| Ok("Done.".into()));
        change(f.state(), |chat| chat["strategy"] = json!(goal)).unwrap();
        for message in ["Help set up routing.", "Use fewer high efforts."] {
            let started = f.act(json!({"action":"send","message":message})).unwrap();
            assert_eq!(f.settled(&started)["entry"]["state"], "done");
        }
        let all = log.lock().unwrap();
        assert_eq!(all.len(), 2);
        assert!(all
            .iter()
            .all(|(used, system, _)| *used == strategy
                && system.contains("only the owner can confirm")));
        assert!(all[1].2.contains("Use fewer high efforts."));
        assert!(all[1].2.contains("<earlier_messages>"));
    }
    let f = Fixture::new();
    assert_eq!(
        f.act(json!({"action":"start","goal":"cheap"}))
            .unwrap_err()
            .code,
        "invalid_goal"
    );
}

#[test]
fn applying_goes_through_the_save_path_with_a_diff_and_can_be_undone() {
    let f = Fixture::new();
    let handler = &f.owner_checks(None);
    {
        let (_, settings) = owner_call(handler, "read_settings", json!({}));
        let revisions = settings["revisions"].clone();
        // Validation names the exact reason and changes nothing.
        let (_, bad) = owner_call(
            handler,
            "validate_configuration",
            json!({"surfaces":{"model_availability":{"rules":[{"scope":"provider","target":"nowhere","maxSlots":2}]}}}),
        );
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["surfaces"][0]["code"], "invalid_model_availability");
        let (_, ok) = owner_call(
            handler,
            "validate_configuration",
            json!({"surfaces":{"model_availability":rule()}}),
        );
        assert_eq!(ok["valid"], true);
        let (error, applied) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Cap Codex at two sessions.","surfaces":{"model_availability":rule()},"based_on":revisions}),
        );
        assert!(!error, "{applied}");
        assert_eq!(applied["changed"], true);
        assert!(applied["diff"].as_array().unwrap().len() >= 1);
    }
    let chat = &chat_view(&read_chat(f.state()).unwrap());
    let revision = chat["revisions"][0].clone();
    assert_eq!(revision["entry"], "owner-test");
    assert_eq!(revision["surfaces"], json!(["model_availability"]));
    assert_eq!(revision["undone"], false);
    assert!(
        revision.get("previous").is_none(),
        "stored values never reach the screen"
    );
    let view = config_read::read_passive(&f.config).unwrap();
    assert_eq!(view["config"]["surfaces"]["model_availability"], rule());
    // Undo restores the previous value through the same save path.
    let undone = f
        .act(json!({"action":"undo","revisionId":revision["id"]}))
        .unwrap();
    assert_eq!(undone["chat"]["revisions"][0]["undone"], true);
    let view = config_read::read_passive(&f.config).unwrap();
    assert_eq!(
        view["config"]["surfaces"]["model_availability"],
        json!({"rules":[]})
    );
    assert_eq!(
        f.act(json!({"action":"undo","revisionId":revision["id"]}))
            .unwrap_err()
            .code,
        "already_undone"
    );
}

#[test]
fn undo_never_overwrites_a_change_made_after_the_apply() {
    let f = Fixture::new();
    let handler = &f.owner_checks(None);
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Cap.","surfaces":{"model_availability":rule()},"based_on":s["revisions"]}),
        );
        assert!(!error, "{r}");
    }
    let id = read_chat(f.state()).unwrap()["revisions"][0]["id"].clone();
    // The owner edits the same surface from Settings.
    let view = config_read::read_passive(&f.config).unwrap();
    config_save::save(
        &f.config,
        &json!({"surface":"model_availability","value":{"rules":[{"scope":"provider","target":"codex-acp","maxSlots":5}]},
            "tokens":{"model_availability":view["tokens"]["model_availability"]}}),
    )
    .unwrap();
    let refused = f.act(json!({"action":"undo","revisionId":id})).unwrap_err();
    assert_eq!(refused.code, "settings_changed_since");
    assert!(refused.message.contains("model_availability"));
    let view = config_read::read_passive(&f.config).unwrap();
    assert_eq!(
        view["config"]["surfaces"]["model_availability"]["rules"][0]["maxSlots"],
        5
    );
}

#[test]
fn invalid_proposals_are_refused_with_exact_reasons_and_leave_the_settings_alone() {
    let f = Fixture::new();
    // Switched on by the owner, but no connected account observes it: the save refuses it.
    switch_on(&f, json!({"codex-acp":["gpt-6-luna"]}));
    let handler = &f.owner_checks(None);
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        let revisions = s["revisions"].clone();
        let apply = |surfaces: Value, based_on: Value| {
            owner_call(
                handler,
                "apply_configuration",
                json!({"summary":"Try.","surfaces":surfaces,"based_on":based_on}),
            )
        };
        // Surfaces outside the assistant's reach.
        let (error, r) = apply(json!({"mcp_servers":{"x":1}}), revisions.clone());
        assert!(error);
        assert_eq!(r["code"], "unsupported_surface");
        assert!(r["reason"]
            .as_str()
            .unwrap()
            .contains("never changed by this assistant"));
        // A value that is not an object.
        let (_, r) = apply(json!({"user_defaults":[1]}), revisions.clone());
        assert_eq!(r["code"], "invalid_value");
        // A change made since the read.
        let mut stale = revisions.clone();
        stale["model_availability"] = json!(123456789);
        let (_, r) = apply(json!({"model_availability":rule()}), stale);
        assert_eq!(r["code"], "settings_changed_since_read");
        // Missing revision proof.
        let (_, r) = apply(json!({"model_availability":rule()}), json!({}));
        assert_eq!(r["code"], "settings_changed_since_read");
        // A part-way failure restores what was already written: the availability rule is
        // saved first, then the auxiliary choice is refused by its own save.
        let mut whole = complete(&s, s["surfaces"]["routing"].clone(), &["gpt-6-luna"]);
        whole["model_availability"] = rule();
        let luna = json!({"engine":"codex-acp","model":"gpt-6-luna","effort":"low"});
        whole["auxiliary_models"] = Value::Object(
            AUX_JOBS
                .iter()
                .map(|j| ((*j).to_owned(), luna.clone()))
                .collect(),
        );
        let (_, r) = apply(whole, revisions.clone());
        assert_eq!(r["code"], "auxiliary_route_unavailable", "{r}");
        assert!(r["reason"]
            .as_str()
            .unwrap()
            .contains("Nothing was changed."));
        let (_, after) = owner_call(handler, "read_settings", json!({}));
        assert_eq!(
            after["surfaces"]["model_availability"],
            s["surfaces"]["model_availability"]
        );
        // A model that is not switched on is refused before anything is written.
        let (_, r) = apply(
            json!({"auxiliary_models":{"commit":{"engine":"codex-acp","model":"gpt-off","effort":"low"}}}),
            revisions.clone(),
        );
        assert_eq!(r["code"], "model_not_switched_on", "{r}");
        assert!(r["reason"].as_str().unwrap().contains("gpt-off"));
        // An empty proposal.
        let (_, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"x","surfaces":{},"based_on":{}}),
        );
        assert_eq!(r["code"], "invalid_request");
    }
    assert_eq!(
        read_chat(f.state()).unwrap()["revisions"],
        json!([]),
        "a refused apply keeps no revision"
    );
}

#[test]
fn tools_are_advertised_with_schemas_and_never_return_secrets() {
    let f = Fixture::new();
    f.model(seen(), |handler| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listed = runtime
            .block_on(handler.handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})))
            .unwrap()
            .unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "read_settings",
                "read_models",
                "read_plans",
                "propose_configuration"
            ]
        );
        for tool in listed["result"]["tools"].as_array().unwrap() {
            assert!(tool["description"].as_str().unwrap().len() > 20);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
        for tool in ["read_settings", "read_models", "read_plans"] {
            let (error, out) = call(handler, tool, json!({}));
            assert!(!error, "{tool}: {out}");
            let text = out.to_string();
            for forbidden in ["sk-", "ghp_", "BEARER", "password", "api_key", "credential"] {
                assert!(
                    !text.to_lowercase().contains(&forbidden.to_lowercase()),
                    "{tool} leaked {forbidden}"
                );
            }
        }
        let (blocked, denied) = call(handler, "apply_configuration", json!({}));
        assert!(blocked);
        assert_eq!(denied["code"], "owner_confirmation_required");
        let (error, out) = call(handler, "delete_everything", json!({}));
        assert!(error);
        assert_eq!(out["code"], "unknown_tool");
        Ok("Read.".into())
    });
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    assert_eq!(f.settled(&started)["entry"]["state"], "done");
}

#[test]
fn the_scrub_withholds_credentials_commands_paths_and_key_like_text() {
    let dirty = json!({
        "label":"Work account","apiKey":"sk-abcdefghijklmnop","api_key":"x",
        "nested":{"password":"p","token":"t","note":"fine","launch_command":["/bin/codex"],
            "value":"ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "opaque":"Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZmdoaWprbG1ubw==",
            "home":"/home/someone/.config"},
        "route":"xr_0123456789abcdef0123456789abcdef0123456789abcdef",
        "revision":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"});
    let clean = scrub(&dirty);
    assert_eq!(clean["label"], "Work account");
    assert_eq!(clean["nested"]["note"], "fine");
    assert_eq!(clean["route"], dirty["route"], "route ids stay readable");
    for key in ["apiKey", "api_key"] {
        assert!(clean.get(key).is_none());
    }
    for key in ["password", "token", "launch_command"] {
        assert!(clean["nested"].get(key).is_none());
    }
    assert_eq!(clean["nested"]["value"], "[withheld]");
    assert_eq!(clean["nested"]["opaque"], "[withheld]");
    assert_eq!(clean["nested"]["home"], "[path]");
}

#[test]
fn the_chat_is_machine_level_never_in_a_project_and_phone_policy_refuses_it() {
    let f = Fixture::new();
    f.model(seen(), |_| Ok("Fine.".into()));
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    f.settled(&started);
    // Only the machine's own private assistant folder exists: no project store, no side chat.
    let kept: Vec<String> = std::fs::read_dir(f.state())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with(".lock") && !n.starts_with('.'))
        .collect();
    assert!(kept.contains(&"settings-assistant".to_owned()), "{kept:?}");
    assert!(
        kept.iter()
            .all(|n| matches!(n.as_str(), "settings-assistant" | "logs")),
        "no project, task or side-chat state is written: {kept:?}"
    );
    let file = chat_path(f.state());
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // The chat is not a task: no task, project or product record names it.
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("task_id") && !text.contains("project_id"));
    // The machine's remote-device allowlist does not carry the operation.
    assert!(!crate::remote_policy::allowed(
        "machine.call",
        &json!({"op":OP,"params":{"action":"history"}})
    ));
    // History and clear.
    let history = f.act(json!({"action":"history"})).unwrap();
    assert_eq!(history["chat"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(history["chat"]["goals"].as_array().unwrap().len(), 3);
    f.act(json!({"action":"clear"})).unwrap();
    assert_eq!(
        f.act(json!({"action":"history"})).unwrap()["chat"]["entries"],
        json!([])
    );
}

#[test]
fn a_second_message_waits_for_the_running_reply_and_a_failed_run_is_shown_as_failed() {
    let f = Fixture::new();
    let gate = Arc::new(Mutex::new(()));
    let hold = gate.lock().unwrap();
    let waiting = gate.clone();
    f.model(seen(), move |_| {
        let _wait = waiting.lock().unwrap();
        Err("engine_failed")
    });
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    assert_eq!(
        f.act(json!({"action":"send","message":"again"}))
            .unwrap_err()
            .code,
        "assistant_busy"
    );
    assert_eq!(
        f.act(json!({"action":"clear"})).unwrap_err().code,
        "assistant_busy"
    );
    drop(hold);
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "failed");
    assert_eq!(polled["entry"]["reason"], "engine_failed");
}

#[test]
fn a_terminal_reply_is_never_busy_and_concurrent_work_waits_for_a_genuine_run() {
    let f = Fixture::new();
    let gate = Arc::new(Mutex::new(()));
    let hold = gate.lock().unwrap();
    let waiting = gate.clone();
    f.model(seen(), move |_| {
        let _wait = waiting.lock().unwrap();
        Ok("Ready.".into())
    });
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    f.published(move |_| {
        // Pause the one reply whose end state is already written while its busy
        // slot still exists. Later replies must not block the fixture again.
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }
    });
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    // A genuinely active run still refuses a second message and a clear.
    assert_eq!(
        f.act(json!({"action":"send","message":"again"}))
            .unwrap_err()
            .code,
        "assistant_busy"
    );
    assert_eq!(
        f.act(json!({"action":"clear"})).unwrap_err().code,
        "assistant_busy"
    );
    drop(hold);
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the reply publishes its end state");
    // The end state is observable now, so this run must no longer be busy.
    let id = started["entryId"].as_str().unwrap();
    let polled = f.act(json!({"action":"poll","entryId":id})).unwrap();
    assert_eq!(polled["entry"]["state"], "done");
    let next = f
        .act(json!({"action":"send","message":"Next."}))
        .expect("a published reply leaves no busy slot");
    let _ = release.send(());
    assert_eq!(f.settled(&next)["entry"]["state"], "done");
    assert_eq!(f.act(json!({"action":"clear"})).unwrap()["cleared"], true);
}

#[test]
fn a_reply_that_is_still_being_published_refuses_clear_send_and_confirm_and_is_not_lost() {
    let f = Fixture::new();
    f.model(seen(), |_| Ok("Ready.".into()));
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // Pause the reply at the start of its publication: nothing is written yet, and
    // another client is free to call the service.
    f.at("before_publish", move |_| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }
    });
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the reply starts publishing");
    let id = started["entryId"].as_str().unwrap();
    for params in [
        json!({"action":"clear"}),
        json!({"action":"send","message":"Next."}),
        json!({"action":"start","goal":"balanced"}),
        json!({"action":"confirm","previewId":"sp_missing"}),
    ] {
        assert_eq!(
            f.act(params.clone()).unwrap_err().code,
            "assistant_busy",
            "{params} must wait for the reply"
        );
    }
    // The refused clear left the entry in place, still running.
    let polled = f.act(json!({"action":"poll","entryId":id})).unwrap();
    assert_eq!(polled["entry"]["state"], "running");
    let _ = release.send(());
    // The answer was written, never lost to a clear.
    let settled = f.settled(&started);
    assert_eq!(settled["entry"]["state"], "done");
    assert_eq!(settled["entry"]["answer"], "Ready.");
}

#[test]
fn a_visibly_finished_reply_never_leaves_the_next_request_meeting_a_busy_slot() {
    let f = Fixture::new();
    f.model(seen(), |_| Ok("Ready.".into()));
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // Pause between writing the end entry and ending the run: the entry is readable
    // and the chat lock is held.
    f.at("written", move |_| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }
    });
    let started = f
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the reply writes its end entry");
    let id = started["entryId"].as_str().unwrap();
    let polled = f.act(json!({"action":"poll","entryId":id})).unwrap();
    assert_eq!(polled["entry"]["state"], "done");
    // Once the done entry can be read, the next request must not meet a busy slot:
    // it waits for the publication to finish and is then accepted.
    let (done_tx, done) = std::sync::mpsc::channel();
    let sender = {
        let config = f.config.clone();
        std::thread::spawn(move || {
            let sent = run(&config, &json!({"action":"send","message":"Next."}));
            let _ = done_tx.send(());
            sent
        })
    };
    assert!(
        done.recv_timeout(Duration::from_millis(300)).is_err(),
        "the request waits while the publication holds the chat"
    );
    let _ = release.send(());
    let next = sender
        .join()
        .unwrap()
        .expect("a finished reply leaves no busy slot");
    assert_eq!(f.settled(&next)["entry"]["state"], "done");
    assert_eq!(f.act(json!({"action":"clear"})).unwrap()["cleared"], true);
}

#[test]
fn a_new_profile_target_must_be_a_valid_name() {
    let f = Fixture::new();
    f.model(seen(), |_| Ok("ok".into()));
    for bad in ["", "Has Caps", "-lead", &"x".repeat(60)] {
        assert_eq!(
            f.act(
                json!({"action":"start","goal":"saving","target":{"kind":"new_profile","name":bad}})
            )
            .unwrap_err()
            .code,
            "invalid_target"
        );
    }
    assert_eq!(
        f.act(json!({"action":"start","goal":"saving","target":{"kind":"elsewhere"}}))
            .unwrap_err()
            .code,
        "invalid_target"
    );
}

#[test]
fn plan_and_usage_facts_are_listed_field_by_field_without_secrets() {
    let view = json!({
        "connections":[{"id":"cn_1","engine":"opencode","label":"OpenKodo","note":"api_key","sessions":3,
            "state":"connected","checkedAt":5,
            "detail":{"provider":"openkodo","authMode":"api_key","keyKind":"sk","endpoint":"https://x.example",
                "launchCommand":"/bin/opencode serve","credential":"keyring","qualified":true}}],
        "usage":[{"engine":"openkodo","providerId":"cn_1","connected":true,"window":"monthly",
            "usedPercent":42.5,"resetAt":"2026-12-31","observedAt":"2026-12-10",
            "windows":[{"name":"monthly","usedPercent":42.5,"resetAt":"2026-12-31","observedAt":"x","token":"t"}]},
            {"engine":"codex","connected":true,"usedPercent":10,"windows":[]}],
        "config":{"quotaObserved":{"codex-acp":[{"window":"5h","percent":3,"windowMinutes":300}],"opencode":[]},
            "modelAvailability":{
                "pace":[{"engine":"codex-acp","connection":"cn_2","window":"weekly","used":10,"remaining":90,
                    "recommendation":"use_plan","recent":[{"date":"2026-12-09","used":2}],"secret":"x"}],
                "slots":[{"key":"provider:opencode/openkodo","active":1,"waiting":0,"maxSlots":20,"rpm":null,
                    "requestsLastMinute":4,"slotsSource":"auto: 20 from plan Go","rpmSource":null}]}}});
    let facts = scrub(&plans(&view, |id| (id == "cn_1").then(|| "Go".to_owned())));
    assert_eq!(facts["connections"][0]["plan"], "Go");
    assert_eq!(facts["connections"][0]["provider"], "openkodo");
    assert_eq!(facts["connections"][0]["sessions"], 3);
    assert_eq!(facts["usage"][0]["plan"], "Go");
    assert_eq!(facts["usage"][0]["windows"][0]["usedPercent"], 42.5);
    assert_eq!(facts["usage"][1]["engine"], "codex");
    assert_eq!(facts["quotaObserved"]["codex-acp"][0]["percent"], 3);
    assert_eq!(facts["pace"][0]["recommendation"], "use_plan");
    assert_eq!(facts["pace"][0]["recent"][0]["used"], 2);
    assert_eq!(facts["slots"][0]["target"], "provider:opencode/openkodo");
    assert_eq!(facts["slots"][0]["maxSlots"], 20);
    assert_eq!(facts["slots"][0]["slotsSource"], "auto: 20 from plan Go");
    let text = facts.to_string();
    for forbidden in [
        "endpoint",
        "launch",
        "credential",
        "keyring",
        "x.example",
        "/bin/",
        "secret",
        "token",
        "keyKind",
    ] {
        assert!(!text.contains(forbidden), "leaked {forbidden}: {text}");
    }
}

/// The owner switches models on from Settings; the assistant only ever sees the result.
fn switch_on(f: &Fixture, enabled: Value) {
    let view = config_read::read_passive(&f.config).unwrap();
    let mut routing = view["config"]["surfaces"]["routing"].clone();
    for (engine, models) in enabled.as_object().unwrap() {
        routing["engines"][engine]["enabled"] = models.clone();
    }
    config_save::save(
        &f.config,
        &json!({"surface":"routing","value":routing,"tokens":{"routing":view["tokens"]["routing"]}}),
    )
    .unwrap();
}

#[test]
fn read_models_lists_only_the_models_the_owner_switched_on() {
    let catalogue = json!({
        "codex-acp":{"observedAt":null,"models":[{"id":"gpt-on","routeId":"a"},{"id":"gpt-off","routeId":"b"}]},
        "claude-agent-acp":{"observedAt":null,"models":[{"id":"opus","routeId":"c"}]},
        "opencode":{"models":[]}});
    let on = std::collections::BTreeMap::from([
        (
            "codex-acp".to_owned(),
            BTreeSet::from(["gpt-on".to_owned()]),
        ),
        ("claude-agent-acp".to_owned(), BTreeSet::new()),
    ]);
    let (shown, none) = usable_models(&catalogue, &on, None);
    assert_eq!(
        shown["codex-acp"]["models"],
        json!([{"id":"gpt-on","routeId":"a"}])
    );
    assert_eq!(shown["claude-agent-acp"]["models"], json!([]));
    assert_eq!(
        none,
        vec!["claude-agent-acp".to_owned(), "opencode".to_owned()]
    );
    let (one, _) = usable_models(&catalogue, &on, Some("codex-acp"));
    assert_eq!(one.len(), 1);
}

#[test]
fn the_assistant_cannot_change_which_models_are_on_or_use_models_that_are_off() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-on"]}));
    seed_aux(&f, "gpt-on");
    let handler = &f.owner_checks(Some(&["gpt-on"]));
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        let revisions = s["revisions"].clone();
        let routing = s["surfaces"]["routing"].clone();
        assert_eq!(
            routing["engines"]["codex-acp"]["enabled"],
            json!(["gpt-on"])
        );
        let validate = |surface: &str, value: Value| {
            owner_call(
                handler,
                "validate_configuration",
                json!({"surfaces":{surface:value}}),
            )
            .1
        };
        let refused = |r: &Value, code: &str, needle: &str| {
            assert_eq!(r["valid"], false, "{r}");
            assert_eq!(r["surfaces"][0]["code"], code, "{r}");
            assert!(
                r["surfaces"][0]["reason"]
                    .as_str()
                    .unwrap()
                    .contains(needle),
                "{r}"
            );
        };
        // Switching a model on (or off) is the owner's.
        let mut more = routing.clone();
        more["engines"]["codex-acp"]["enabled"] = json!(["gpt-on", "gpt-off"]);
        refused(
            &validate("routing", more.clone()),
            "enabled_models_are_the_owners",
            "codex-acp/gpt-off",
        );
        let mut fewer = routing.clone();
        fewer["engines"]["codex-acp"]["enabled"] = json!([]);
        refused(
            &validate("routing", fewer),
            "enabled_models_are_the_owners",
            "codex-acp/gpt-on",
        );
        // Apply refuses it too, and writes nothing.
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Try.","surfaces":{"routing":more},"based_on":revisions}),
        );
        assert!(error);
        assert_eq!(r["code"], "enabled_models_are_the_owners");
        // References to a model that is off.
        let mut auto = routing.clone();
        auto["engines"]["codex-acp"]["auto"] = json!(["gpt-off"]);
        refused(
            &validate("routing", auto),
            "model_not_switched_on",
            "codex-acp/gpt-off",
        );
        let mut tiers = routing.clone();
        tiers["engines"]["codex-acp"]["tiers"] = json!({"gpt-off":["standard"]});
        refused(
            &validate("routing", tiers),
            "model_not_switched_on",
            "gpt-off",
        );
        let mut pin = routing.clone();
        pin["pins"] = json!({"review":{"engine":"claude-agent-acp","model":"opus","effort":null}});
        refused(
            &validate("routing", pin),
            "model_not_switched_on",
            "claude-agent-acp/opus",
        );
        let mut coordinator = routing.clone();
        coordinator["coordinatorModels"] =
            json!([{"engine":"codex-acp","model":"gpt-off","tiers":{"standard":["low","high"]}}]);
        refused(
            &validate("routing", coordinator),
            "model_not_switched_on",
            "codex-acp/gpt-off",
        );
        refused(
            &validate(
                "auxiliary_models",
                json!({"commit":{"engine":"codex-acp","model":"gpt-off","effort":"low"}}),
            ),
            "model_not_switched_on",
            "commit auxiliary",
        );
        refused(
            &validate(
                "user_defaults",
                json!({"coordinator":{"engine":"codex-acp","model":"gpt-off","parameters":{}}}),
            ),
            "model_not_switched_on",
            "default coordinator",
        );
        refused(
            &validate(
                "model_availability",
                json!({"rules":[{"scope":"model","target":"codex-acp/gpt-off","maxSlots":1}]}),
            ),
            "model_not_switched_on",
            "codex-acp/gpt-off",
        );
        // Provider rules, and a configuration using only switched-on models, still apply.
        let ok = validate("model_availability", rule());
        assert_eq!(ok["valid"], true, "{ok}");
        let mut allowed = routing.clone();
        allowed["engines"]["codex-acp"]["auto"] = json!(["gpt-on"]);
        allowed["engines"]["codex-acp"]["tiers"] = json!({"gpt-on":["standard"]});
        let whole = complete(&s, allowed.clone(), &["gpt-on"]);
        let ok = validate("routing", whole["routing"].clone());
        assert_eq!(ok["valid"], true, "{ok}");
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Use gpt-on.","surfaces":whole,"based_on":revisions}),
        );
        assert!(!error, "{r}");
        assert_eq!(r["changed"], true);
        let (_, after) = owner_call(handler, "read_settings", json!({}));
        assert_eq!(
            after["surfaces"]["routing"]["engines"]["codex-acp"]["enabled"],
            json!(["gpt-on"])
        );
    }
}

/// Writes the auxiliary choices straight to the owner's file, as an earlier configuration
/// would have: the fixture observes no account, so the save path cannot accept them.
fn seed_aux(f: &Fixture, model: &str) {
    let choice = json!({"engine":"codex-acp","model":model,"effort":"low"});
    let body: Map<String, Value> = AUX_JOBS
        .iter()
        .map(|j| ((*j).to_owned(), choice.clone()))
        .collect();
    let path = f.root.join("config/cortex/auxiliary-models.json");
    std::fs::write(&path, serde_json::to_vec(&Value::Object(body)).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
/// Completes a routing value for the selection: automatic, a tier, efforts, preferred work
/// and a coordinator for each model, keeping whatever the value already says.
fn fill(routing: &mut Value, models: &[&str]) {
    let engine = "codex-acp";
    for m in models {
        let auto = routing["engines"][engine]["auto"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !auto.iter().any(|a| a == m) {
            let mut a = auto;
            a.push(json!(m));
            routing["engines"][engine]["auto"] = json!(a);
        }
        if routing["engines"][engine]["tiers"][m].is_null() {
            routing["engines"][engine]["tiers"][m] = json!(["standard"]);
        }
        let tier = match &routing["engines"][engine]["tiers"][m] {
            Value::Array(a) => a[0].clone(),
            other => other.clone(),
        };
        let p = &mut routing["engines"][engine]["policy"][m];
        if !p.is_object() {
            *p = json!({});
        }
        if p["preferredFor"].is_null() {
            p["preferredFor"] = json!(["review"]);
        }
        if p["tierEfforts"].is_null() && p["effortLadder"].is_null() {
            let tier = tier.as_str().unwrap_or("standard").to_owned();
            p["tierEfforts"] = json!({tier:{"min":"low","max":"high"}});
        }
    }
    if !routing["coordinatorModels"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        routing["coordinatorModels"] = json!([{"engine":engine,"model":models[0],"tiers":{"standard":{"min":"low","max":"high"}}}]);
    }
}
/// Every surface of a complete first configuration, built on what read_settings returned.
fn complete(s: &Value, routing: Value, models: &[&str]) -> Value {
    let mut routing = routing;
    fill(&mut routing, models);
    let mut defaults = s["surfaces"]["user_defaults"].clone();
    defaults["autoCoordinator"] =
        json!({"mode":"auto","strategy":"balanced","adaptiveEscalation":true});
    json!({"routing":routing,"model_availability":s["surfaces"]["model_availability"],
        "auxiliary_models":s["surfaces"]["auxiliary_models"],"user_defaults":defaults})
}
fn engage(routing: &Value, auto: Value, tiers: Value, policy: Value) -> Value {
    let mut r = routing.clone();
    r["engines"]["codex-acp"]["auto"] = auto;
    r["engines"]["codex-acp"]["tiers"] = tiers;
    r["engines"]["codex-acp"]["policy"] = policy;
    r
}

#[test]
fn the_selection_is_validated_remembered_shown_and_changeable() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b"]}));
    let log = seen();
    f.model(log.clone(), |_| Ok("Done.".into()));
    let bad = |models: Value| {
        f.act(json!({"action":"send","message":"Configure routing.","models":models}))
            .unwrap_err()
    };
    assert_eq!(
        bad(json!([{"engine":"codex-acp","id":"gpt-off"}])).code,
        "model_not_switched_on"
    );
    assert!(bad(json!([{"engine":"codex-acp","id":"gpt-off"}]))
        .message
        .contains("codex-acp/gpt-off"));
    assert_eq!(bad(json!([])).code, "invalid_models");
    assert_eq!(
        bad(json!([{"engine":"nowhere","id":"x"}])).code,
        "invalid_models"
    );
    assert_eq!(bad(json!("all")).code, "invalid_models");
    assert!(
        f.act(json!({"action":"history"})).unwrap()["chat"]["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // A selection is stored on the chat and on the entry, and told to the model as data.
    let started = f
        .act(json!({"action":"send","message":"Configure routing.","models":[{"engine":"codex-acp","id":"gpt-a"}]}))
        .unwrap();
    let polled = f.settled(&started);
    let one = json!([{"engine":"codex-acp","id":"gpt-a"}]);
    assert_eq!(polled["chat"]["models"], one);
    assert_eq!(polled["entry"]["models"], one);
    assert!(log.lock().unwrap()[0].2.contains("<selected_models>"));
    assert!(log.lock().unwrap()[0].2.contains("gpt-a"));
    // A follow-up keeps it; a follow-up that names models changes it.
    f.settled(
        &f.act(json!({"action":"send","message":"More effort."}))
            .unwrap(),
    );
    assert_eq!(
        f.act(json!({"action":"history"})).unwrap()["chat"]["models"],
        one
    );
    let both = json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}]);
    let changed = f
        .act(json!({"action":"send","message":"Configure routing.","models":both}))
        .unwrap();
    assert_eq!(f.settled(&changed)["chat"]["models"], both);
    // Without any selection the assistant takes every switched-on model.
    let fresh = Fixture::new();
    switch_on(&fresh, json!({"codex-acp":["gpt-a","gpt-b"]}));
    fresh.model(seen(), |_| Ok("ok".into()));
    let all = fresh
        .act(json!({"action":"send","message":"Configure routing."}))
        .unwrap();
    assert_eq!(fresh.settled(&all)["chat"]["models"], both);
}

#[test]
fn every_selected_model_must_be_engaged_and_the_rest_is_normalized() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b","gpt-c"]}));
    seed_aux(&f, "gpt-a");
    let handler = &f.owner_checks(Some(&["gpt-a", "gpt-b"]));
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        assert_eq!(
            s["selectedModels"],
            json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}])
        );
        let routing = s["surfaces"]["routing"].clone();
        // Only the selection is offered to the model.
        let (_, listed) = owner_call(handler, "read_models", json!({"engine":"codex-acp"}));
        let ids: Vec<&str> = listed["engines"]["codex-acp"]["models"]
            .as_array()
            .map(|m| m.iter().filter_map(|m| m["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(!ids.contains(&"gpt-c"), "{listed}");
        let validate = |value: Value| {
            owner_call(
                handler,
                "validate_configuration",
                json!({"surfaces":{"routing":value}}),
            )
            .1
        };
        // A selected model left out is refused, named, with the fields that fix it.
        let r = validate(engage(
            &routing,
            json!(["gpt-a"]),
            json!({"gpt-a":["deep"]}),
            json!({}),
        ));
        assert_eq!(r["valid"], false, "{r}");
        assert_eq!(r["surfaces"][0]["code"], "selected_models_not_engaged");
        let why = r["surfaces"][0]["reason"].as_str().unwrap();
        assert!(
            why.contains("codex-acp/gpt-b") && !why.contains("gpt-a"),
            "{why}"
        );
        assert!(why.contains("models.codex-acp.auto"), "{why}");
        // Automatic without a tier is not engaged.
        let r = validate(engage(
            &routing,
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"]}),
            json!({}),
        ));
        assert!(
            r["surfaces"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("models.codex-acp.tiers.gpt-b"),
            "{r}"
        );
        // An unselected switched-on model may not be engaged.
        let r = validate(engage(
            &routing,
            json!(["gpt-a", "gpt-b", "gpt-c"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"],"gpt-c":["light"]}),
            json!({}),
        ));
        assert_eq!(r["surfaces"][0]["code"], "unselected_model_engaged", "{r}");
        assert!(r["surfaces"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("codex-acp/gpt-c"));
        // An unselected model outside the automatic pool newly given tiers, preferred work or tier
        // efforts is refused with the fields named; the proposal is never turned into another one.
        let outside = engage(
            &routing,
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"],"gpt-c":["standard"]}),
            json!({"gpt-a":{"preferredFor":["review"]},
                "gpt-c":{"preferredFor":["review"],"preferredWhen":"hard bugs","maxEffort":"high",
                    "tierEfforts":{"standard":{"min":"low","max":"high"}}}}),
        );
        let r = validate(outside.clone());
        assert_eq!(r["valid"], false, "{r}");
        assert_eq!(
            r["surfaces"][0]["code"], "model_outside_automatic_pool",
            "{r}"
        );
        let why = r["surfaces"][0]["reason"].as_str().unwrap();
        for needle in [
            "codex-acp/gpt-c",
            "tiers",
            "preferred work",
            "preferred-when",
            "tier efforts",
            "models.<engine>.auto",
        ] {
            assert!(why.contains(needle), "{needle}: {why}");
        }
        assert!(!why.contains("gpt-a") && !why.contains("gpt-b"), "{why}");
        // A quota window naming it is refused as well.
        let mut quota = engage(
            &routing,
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({"gpt-a":{"preferredFor":["review"]}}),
        );
        quota["engines"]["codex-acp"]["quota"] =
            json!([{"window":"primary","models":["gpt-a","gpt-c"]}]);
        let r = validate(quota);
        assert_eq!(
            r["surfaces"][0]["code"], "model_outside_automatic_pool",
            "{r}"
        );
        assert!(
            r["surfaces"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("codex-acp/gpt-c (quota window primary)"),
            "{r}"
        );
        // Applying it is refused too, and nothing is written.
        let (error, refused) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Use gpt-a and gpt-b.","surfaces":complete(&s, outside, &["gpt-a","gpt-b"]),"based_on":s["revisions"]}),
        );
        assert!(error, "{refused}");
        assert_eq!(refused["code"], "model_outside_automatic_pool", "{refused}");
        // The owner's shape for an unselected model that stays manual-only (an effort setting only) is valid.
        let proposal = engage(
            &routing,
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({"gpt-a":{"preferredFor":["review"]},"gpt-c":{"maxEffort":"high"}}),
        );
        let r = validate(proposal.clone());
        assert_eq!(r["valid"], true, "{r}");
        let (error, applied) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Use gpt-a and gpt-b.","surfaces":complete(&s, proposal, &["gpt-a","gpt-b"]),"based_on":s["revisions"]}),
        );
        assert!(!error, "{applied}");
        assert_eq!(applied["normalized"], json!([]));
        let (_, after) = owner_call(handler, "read_settings", json!({}));
        let saved = &after["surfaces"]["routing"]["engines"]["codex-acp"];
        assert_eq!(saved["auto"], json!(["gpt-a", "gpt-b"]));
        assert!(saved["tiers"].get("gpt-c").is_none(), "{saved}");
        assert_eq!(saved["policy"]["gpt-c"]["maxEffort"], "high");
        assert!(
            saved["policy"]["gpt-c"]["preferredFor"].is_null(),
            "{saved}"
        );
        assert!(
            saved["policy"]["gpt-c"]["preferredWhen"].is_null(),
            "{saved}"
        );
        assert_eq!(saved["policy"]["gpt-a"]["preferredFor"], json!(["review"]));
        assert_eq!(saved["enabled"], json!(["gpt-a", "gpt-b", "gpt-c"]));
    }
    assert_eq!(
        read_chat(f.state()).unwrap()["revisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_saved_legacy_field_outside_the_pool_is_normalized_but_a_new_one_is_refused() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b","gpt-c"]}));
    let mut view = config_read::read_passive(&f.config).unwrap();
    let selected: Vec<Pair> = ["gpt-a", "gpt-b"]
        .iter()
        .map(|m| ("codex-acp".to_owned(), (*m).to_owned()))
        .collect();
    // The saved configuration already carries legacy fields for the unselected gpt-c.
    let mut legacy = view["config"]["surfaces"]["routing"].clone();
    legacy["engines"]["codex-acp"]["auto"] = json!(["gpt-a", "gpt-b"]);
    legacy["engines"]["codex-acp"]["tiers"] =
        json!({"gpt-a":["deep"],"gpt-b":["light"],"gpt-c":["standard"]});
    legacy["engines"]["codex-acp"]["policy"] =
        json!({"gpt-c":{"preferredFor":["review"],"maxEffort":"high"}});
    view["config"]["surfaces"]["routing"] = legacy.clone();
    // Resubmitting them unchanged is not a new proposal: it is normalized, not refused.
    let (out, cleared) = selection_rule(&view, &selected, &legacy).unwrap();
    assert_eq!(cleared, ["codex-acp/gpt-c: cleared tiers, preferred work"]);
    assert!(out["engines"]["codex-acp"]["tiers"].get("gpt-c").is_none());
    assert_eq!(
        out["engines"]["codex-acp"]["policy"]["gpt-c"]["maxEffort"],
        "high"
    );
    // Changing one is a new proposal for a model outside the pool.
    let mut changed = legacy.clone();
    changed["engines"]["codex-acp"]["policy"]["gpt-c"]["preferredFor"] = json!(["testing"]);
    let refused = selection_rule(&view, &selected, &changed).unwrap_err();
    assert_eq!(refused.0, "model_outside_automatic_pool");
    assert!(
        refused.1.contains("codex-acp/gpt-c (preferred work)"),
        "{}",
        refused.1
    );
}

#[test]
fn the_save_clears_the_owners_shape_and_the_assistant_never_leaves_it_behind() {
    // Automatic off with preferred work kept is what the page flags; a proposal newly carrying it for a
    // model that stays out is refused, and a file saved with it is normalized and validates.
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b"]}));
    seed_aux(&f, "gpt-a");
    let handler = &f.owner_checks(Some(&["gpt-a"]));
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        let routing = s["surfaces"]["routing"].clone();
        // A new tier and preferred work for the model that stays out is refused, not normalized.
        let outside = engage(
            &routing,
            json!(["gpt-a"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({"gpt-b":{"preferredFor":["testing"]}}),
        );
        let (error, refused) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Only gpt-a.","surfaces":complete(&s, outside, &["gpt-a"]),"based_on":s["revisions"]}),
        );
        assert!(error, "{refused}");
        assert_eq!(refused["code"], "model_outside_automatic_pool", "{refused}");
        let proposal = engage(
            &routing,
            json!(["gpt-a"]),
            json!({"gpt-a":["deep"]}),
            json!({}),
        );
        let (error, applied) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Only gpt-a.","surfaces":complete(&s, proposal, &["gpt-a"]),"based_on":s["revisions"]}),
        );
        assert!(!error, "{applied}");
    }
    let view = config_read::read_passive(&f.config).unwrap();
    let mut bad = view["config"]["surfaces"]["routing"].clone();
    bad["engines"]["codex-acp"]["policy"]["gpt-b"] = json!({"preferredFor":["testing"]});
    config_save::save(
        &f.config,
        &json!({"surface":"routing","value":bad,"tokens":{"routing":view["tokens"]["routing"]}}),
    )
    .unwrap();
    let after = config_read::read_passive(&f.config).unwrap();
    let policy = &after["config"]["surfaces"]["routing"]["engines"]["codex-acp"]["policy"]["gpt-b"];
    assert!(policy["preferredFor"].is_null(), "{policy}");
}

#[test]
fn settings_writer_reports_what_is_missing_from_an_incomplete_configuration() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b"]}));
    seed_aux(&f, "gpt-a");
    let handler = &f.owner_checks(Some(&["gpt-a", "gpt-b"]));
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        // The new surfaces are advertised and read.
        assert!(s["surfaces"]["mcp_policy"]["servers"].is_object(), "{s}");
        assert!(
            s["surfaces"]["connection_limits"]["maxConcurrentSessions"].is_object(),
            "{s}"
        );
        // Routing only, models without preferred work or efforts, no coordinator: refused, itemized.
        let thin = engage(
            &s["surfaces"]["routing"],
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({}),
        );
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Thin.","surfaces":{"routing":thin.clone()},"based_on":s["revisions"]}),
        );
        assert!(error);
        assert_eq!(r["code"], "configuration_incomplete", "{r}");
        let why = r["reason"].as_str().unwrap();
        for needle in [
            "model_availability",
            "user_defaults",
            "codex-acp/gpt-a: non-empty policy.gpt-a.preferredFor",
            "codex-acp/gpt-b: policy.gpt-b.tierEfforts or policy.gpt-b.effortLadder",
            "routing.coordinatorModels",
        ] {
            assert!(why.contains(needle), "{needle}: {why}");
        }
        assert!(
            !why.contains("auxiliary_models:"),
            "the seeded jobs are complete: {why}"
        );
        // A complete one (routing, availability, auxiliary jobs, defaults) is accepted and every surface shows.
        let whole = complete(&s, thin, &["gpt-a", "gpt-b"]);
        let mut whole = whole;
        whole["model_availability"] = rule();
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Whole.","surfaces":whole,"based_on":s["revisions"]}),
        );
        assert!(!error, "{r}");
        let surfaces: Vec<&str> = r["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            surfaces,
            ["routing", "model_availability", "user_defaults"],
            "{r}"
        );
        assert_eq!(r["configured"]["models"].as_array().unwrap().len(), 2);
        assert_eq!(
            r["configured"]["models"][0]["preferredFor"],
            json!(["review"])
        );
        // The new surfaces are checked: unknown servers and connections, out-of-range limits.
        let (_, v) = owner_call(
            handler,
            "validate_configuration",
            json!({"surfaces":{
            "mcp_policy":{"servers":{"nowhere":{"network":false}}},
            "connection_limits":{"maxConcurrentSessions":{"cn_000000000001":99}}}}),
        );
        assert_eq!(v["valid"], false);
        let code = |name: &str| {
            v["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["surface"] == name)
                .unwrap()["code"]
                .clone()
        };
        assert_eq!(code("mcp_policy"), "invalid_mcp_policy", "{v}");
        assert_eq!(
            code("connection_limits"),
            "invalid_connection_limits",
            "{v}"
        );
    }
    assert_eq!(
        read_chat(f.state()).unwrap()["revisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// Every file below `root`, for a before/after comparison of machine state.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                walk(&path, out);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.insert(path, bytes);
            }
        }
    }
    let mut out = Default::default();
    walk(root, &mut out);
    out
}

#[test]
fn settings_assistant_compare_is_read_only_and_matches_the_staged_display() {
    let f = Fixture::new();
    let models = f.inventory();
    let log = seen();
    f.model(log.clone(), |_| panic!("a comparison started a model"));
    let owner = f.root.join("config/cortex");
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({"version":1,"servers":{}}),
    );
    let owner_before = tree(&owner);
    let state_before = tree(f.state());
    let mut compared = Vec::new();
    for (goal, coordinator, implementation, review) in [
        ("saving", "gpt-6.1-terra", "gpt-6.1-terra", "sonnet"),
        ("balanced", "opus", "gpt-6.2-sol", "sonnet"),
        ("quality", "gpt-6.2-astra", "gpt-6.2-sol", "opus"),
    ] {
        let params = json!({"action":"compare","goal":goal,"models":models});
        let first = f.act(params.clone()).unwrap();
        let second = f.act(params).unwrap();
        assert_eq!(first, second, "compare is deterministic");
        assert_eq!(first.as_object().unwrap().len(), 1);
        let comparison = &first["comparison"];
        assert!(comparison.is_object(), "{first}");
        assert!(comparison.get("id").is_none(), "{comparison}");
        assert_eq!(comparison["goal"], goal);
        assert_eq!(comparison["reference"], "absent");
        assert_eq!(comparison["sections"].as_array().unwrap().len(), 6);
        assert_eq!(comparison["coordinator"]["model"], coordinator);
        assert_eq!(
            comparison["work"]["implementation"]["primary"]["model"],
            implementation
        );
        assert_ne!(
            comparison["work"]["implementation"]["backup"]["model"],
            implementation
        );
        assert_eq!(comparison["work"]["review"]["primary"]["model"], review);
        let rendered = comparison.to_string();
        for private in ["/bin/true", "cn_000000000000", "oracle"] {
            assert!(!rendered.contains(private), "compare leaked {private}");
        }
        compared.push(first["comparison"].clone());
    }
    // Reading wrote neither machine settings nor machine state.
    assert_eq!(tree(&owner), owner_before, "compare wrote owner files");
    assert_eq!(tree(f.state()), state_before, "compare wrote machine state");
    assert_eq!(
        f.act(json!({"action":"confirm","previewId":"compare"}))
            .unwrap_err()
            .code,
        "preview_stale"
    );
    assert!(log.lock().unwrap().is_empty(), "compare dispatched a model");
    // The staged preview displays exactly the same projection without its identity.
    let mut previous = Vec::new();
    for (goal, comparison) in ["saving", "balanced", "quality"].into_iter().zip(compared) {
        let staged = f
            .act(json!({"action":"start","goal":goal,"models":models}))
            .unwrap()["preview"]
            .clone();
        let mut shown = staged.clone();
        shown.as_object_mut().unwrap().remove("id");
        assert_eq!(comparison, shown, "one generator, one projection");
        previous.push(comparison["work"].clone());
    }
    assert!(previous.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn settings_assistant_compare_reports_infinity_and_skips_only_the_apply_guards() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({"version":1,"servers":{}}),
    );
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(
        &f.config,
        &json!({"action":"profile","verb":"create","name":"infinity",
            "expected_revision":view["tokens"]["routing_profiles"],
            "expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    // An active `infinity` refuses to be applied, but it can be compared.
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":models}))
            .unwrap_err()
            .code,
        "protected_reference"
    );
    let owner_before = tree(&owner);
    let state_before = tree(f.state());
    let reply = f
        .act(json!({"action":"compare","goal":"balanced","models":models}))
        .unwrap();
    let comparison = &reply["comparison"];
    assert_eq!(comparison["activeProfile"], "infinity");
    assert_eq!(comparison["reference"], "present");
    let routing = &comparison["sections"][0];
    assert_eq!(routing["section"], "routing");
    assert_eq!(routing["infinity"]["status"], "compared");
    assert_eq!(tree(&owner), owner_before);
    assert_eq!(tree(f.state()), state_before);
    // A second saved profile is selectable for comparison but still needs replacement
    // (or another active profile) before an apply.
    let view = config_read::read_passive(&f.config).unwrap();
    config_action::action(
        &f.config,
        &json!({"action":"profile","verb":"create","name":"balance",
            "expected_revision":view["tokens"]["routing_profiles"],
            "expected_revisions":view["tokens"]["profile_sections"]}),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        f.act(json!({"action":"start","goal":"balanced","models":models,
            "target":{"kind":"saved_profile","name":"balance","replace":false}}))
            .unwrap_err()
            .code,
        "profile_is_selected"
    );
    let compared = f
        .act(json!({"action":"compare","goal":"balanced","models":models,
            "target":{"kind":"saved_profile","name":"balance","replace":false}}))
        .unwrap();
    assert_eq!(compared["comparison"]["target"]["name"], "balance");
    assert_eq!(compared["comparison"]["reference"], "present");
}

#[test]
fn settings_assistant_compare_refuses_invalid_inputs_and_keeps_an_unrelated_card() {
    let f = Fixture::new();
    let models = f.inventory();
    let owner = f.root.join("config/cortex");
    f.write_private(
        &owner.join("mcp-servers.json"),
        &json!({"version":1,"servers":{}}),
    );
    // A legitimate, independent preview is pending while every comparison below runs.
    let staged = f
        .act(json!({"action":"start","goal":"balanced","models":models}))
        .unwrap()["preview"]
        .clone();
    let chat = f.state().join("settings-assistant/chat.json");
    let chat_before = std::fs::read(&chat).unwrap();
    let owner_before = tree(&owner);
    let state_before = tree(f.state());
    let codex = json!({"engine":"codex-acp","id":"gpt-6.2-sol"});
    for (params, expected) in [
        (
            json!({"action":"compare","goal":"cheap","models":models}),
            "invalid_goal",
        ),
        (
            json!({"action":"compare","goal":"balanced"}),
            "invalid_models",
        ),
        (
            json!({"action":"compare","goal":"balanced","models":[]}),
            "invalid_models",
        ),
        (
            json!({"action":"compare","goal":"balanced",
                "models":[{"engine":"codex-acp","id":"gpt-unknown"}]}),
            "model_not_switched_on",
        ),
        (
            json!({"action":"compare","goal":"balanced","models":[codex],
                "target":{"kind":"other"}}),
            "invalid_target",
        ),
        (
            json!({"action":"compare","goal":"balanced","models":[codex],
                "automationModels":[{"engine":"claude-agent-acp","id":"opus"}]}),
            "invalid_automation_opt_in",
        ),
        (
            json!({"action":"compare","goal":"balanced","models":[codex],
                "automationModels":[{"engine":"opencode","id":"openkodo/demo"}]}),
            "invalid_automation_opt_in",
        ),
    ] {
        assert_eq!(
            f.act(params.clone()).unwrap_err().code,
            expected,
            "{params}"
        );
    }
    assert_eq!(std::fs::read(&chat).unwrap(), chat_before);
    assert_eq!(tree(&owner), owner_before);
    assert_eq!(tree(f.state()), state_before);
    // The unrelated card is still the exact staged one and still applies.
    let applied = f
        .act(json!({"action":"confirm","previewId":staged["id"]}))
        .unwrap();
    assert_eq!(applied["applied"]["changed"], true, "{applied}");
}

#[test]
fn mcp_policy_is_set_through_the_registry_save_and_never_touches_launch_details() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a"]}));
    let body = r#"{"version":1,"servers":{"tools":{"command":"/never/launch","args":["--x"],"enabled":true,
        "allowed_tools":["read","write"],"read_only_tools":[],"network":false,"env":{"TOKEN":"secret-value"}}}}"#;
    let registry = f.root.join("config/cortex/mcp-servers.json");
    std::fs::write(&registry, body).unwrap();
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o600)).unwrap();
    let handler = &f.owner_checks(Some(&["gpt-a"]));
    {
        let (_, s) = owner_call(handler, "read_settings", json!({}));
        assert_eq!(
            s["surfaces"]["mcp_policy"]["servers"]["tools"]["allowedTools"],
            json!(["read", "write"])
        );
        assert!(
            !s.to_string().contains("secret-value") && !s.to_string().contains("/never/launch")
        );
        let check = |policy: Value| {
            owner_call(
                handler,
                "validate_configuration",
                json!({"surfaces":{"mcp_policy":{"servers":{"tools":policy}}}}),
            )
            .1
        };
        assert_eq!(
            check(json!({"enabled":false}))["surfaces"][0]["code"],
            "mcp_enabled_is_the_owners"
        );
        assert_eq!(
            check(json!({"network":true}))["surfaces"][0]["code"],
            "mcp_network_is_the_owners"
        );
        assert_eq!(
            check(json!({"command":"x"}))["surfaces"][0]["code"],
            "invalid_mcp_policy"
        );
        let ok = check(json!({"roles":["worker"],"readOnlyTools":["read"]}));
        assert_eq!(ok["valid"], true, "{ok}");
        let (error, r) = owner_call(
            handler,
            "apply_configuration",
            json!({"summary":"Review reads.",
            "surfaces":{"mcp_policy":{"servers":{"tools":{"roles":["worker"],"readOnlyTools":["read"]}}}},
            "based_on":s["revisions"]}),
        );
        // Only a first, complete configuration may stand alone; this one is refused as incomplete.
        assert!(error);
        assert_eq!(r["code"], "configuration_incomplete");
    }
    let saved = std::fs::read_to_string(&registry).unwrap();
    assert!(
        saved.contains("secret-value") && saved.contains("/never/launch"),
        "untouched: {saved}"
    );
}

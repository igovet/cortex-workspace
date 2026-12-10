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
fn seen() -> Arc<Mutex<Vec<(Strategy, String, String)>>> {
    Default::default()
}
fn rule() -> Value {
    json!({"rules":[{"scope":"provider","target":"codex-acp","maxSlots":2}]})
}

#[test]
fn each_goal_starts_a_session_on_its_strategy_and_the_chat_remembers_it() {
    for (goal, strategy) in [
        ("saving", Strategy::Fast),
        ("balanced", Strategy::Balanced),
        ("quality", Strategy::Quality),
    ] {
        let f = Fixture::new();
        let log = seen();
        f.model(log.clone(), |_| Ok("Done.".into()));
        let started = f.act(json!({"action":"start","goal":goal})).unwrap();
        let polled = f.settled(&started);
        assert_eq!(polled["entry"]["state"], "done");
        assert_eq!(polled["chat"]["strategy"], goal);
        let (used, system, prompt) = log.lock().unwrap()[0].clone();
        assert_eq!(used, strategy);
        assert!(system.contains(GOALS.iter().find(|g| g.id == goal).unwrap().label));
        assert!(prompt.contains("<owner_message>"));
        // A free-text follow-up needs no goal again: it runs on the remembered one.
        let more = f
            .act(json!({"action":"send","message":"Use fewer high efforts."}))
            .unwrap();
        f.settled(&more);
        let all = log.lock().unwrap().clone();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].0, strategy);
        assert!(all[1].2.contains("Use fewer high efforts."));
        assert!(
            all[1].2.contains("<earlier_messages>"),
            "the earlier exchange is carried"
        );
    }
    let f = Fixture::new();
    assert_eq!(
        f.act(json!({"action":"send","message":"hi"}))
            .unwrap_err()
            .code,
        "goal_required"
    );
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
    let log = seen();
    f.model(log, |handler| {
        let (_, settings) = call(handler, "read_settings", json!({}));
        let revisions = settings["revisions"].clone();
        // Validation names the exact reason and changes nothing.
        let (_, bad) = call(
            handler,
            "validate_configuration",
            json!({"surfaces":{"model_availability":{"rules":[{"scope":"provider","target":"nowhere","maxSlots":2}]}}}),
        );
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["surfaces"][0]["code"], "invalid_model_availability");
        let (_, ok) = call(handler, "validate_configuration", json!({"surfaces":{"model_availability":rule()}}));
        assert_eq!(ok["valid"], true);
        let (error, applied) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Cap Codex at two sessions.","surfaces":{"model_availability":rule()},"based_on":revisions}),
        );
        assert!(!error, "{applied}");
        assert_eq!(applied["changed"], true);
        assert!(applied["diff"].as_array().unwrap().len() >= 1);
        Ok("Applied.".into())
    });
    let started = f.act(json!({"action":"start","goal":"balanced"})).unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
    let chat = &polled["chat"];
    let revision = chat["revisions"][0].clone();
    assert_eq!(revision["entry"], started["entryId"]);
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
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        let (error, r) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Cap.","surfaces":{"model_availability":rule()},"based_on":s["revisions"]}),
        );
        assert!(!error, "{r}");
        Ok("ok".into())
    });
    let started = f.act(json!({"action":"start","goal":"saving"})).unwrap();
    let polled = f.settled(&started);
    let id = polled["chat"]["revisions"][0]["id"].clone();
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
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        let revisions = s["revisions"].clone();
        let apply = |surfaces: Value, based_on: Value| {
            call(
                handler,
                "apply_configuration",
                json!({"summary":"Try.","surfaces":surfaces,"based_on":based_on}),
            )
        };
        // Surfaces outside the assistant's reach.
        let (error, r) = apply(json!({"mcp_servers":{"x":1}}), revisions.clone());
        assert!(error);
        assert_eq!(r["code"], "unsupported_surface");
        assert!(r["reason"].as_str().unwrap().contains("never changed by this assistant"));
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
        whole["auxiliary_models"] = Value::Object(AUX_JOBS.iter().map(|j| ((*j).to_owned(), luna.clone())).collect());
        let (_, r) = apply(whole, revisions.clone());
        assert_eq!(r["code"], "auxiliary_route_unavailable", "{r}");
        assert!(r["reason"].as_str().unwrap().contains("Nothing was changed."));
        let (_, after) = call(handler, "read_settings", json!({}));
        assert_eq!(after["surfaces"]["model_availability"], s["surfaces"]["model_availability"]);
        // A model that is not switched on is refused before anything is written.
        let (_, r) = apply(
            json!({"auxiliary_models":{"commit":{"engine":"codex-acp","model":"gpt-off","effort":"low"}}}),
            revisions.clone(),
        );
        assert_eq!(r["code"], "model_not_switched_on", "{r}");
        assert!(r["reason"].as_str().unwrap().contains("gpt-off"));
        // An empty proposal.
        let (_, r) = call(handler, "apply_configuration", json!({"summary":"x","surfaces":{},"based_on":{}}));
        assert_eq!(r["code"], "invalid_request");
        Ok("Nothing applied.".into())
    });
    let started = f.act(json!({"action":"start","goal":"quality"})).unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
    assert_eq!(
        polled["chat"]["revisions"],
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
                "validate_configuration",
                "apply_configuration"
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
        let (error, out) = call(handler, "delete_everything", json!({}));
        assert!(error);
        assert_eq!(out["code"], "unknown_tool");
        Ok("Read.".into())
    });
    let started = f.act(json!({"action":"start","goal":"balanced"})).unwrap();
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
    let started = f.act(json!({"action":"start","goal":"saving"})).unwrap();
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
    let started = f.act(json!({"action":"start","goal":"saving"})).unwrap();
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
    for forbidden in ["endpoint", "launch", "credential", "keyring", "x.example", "/bin/", "secret", "token", "keyKind"] {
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
        ("codex-acp".to_owned(), BTreeSet::from(["gpt-on".to_owned()])),
        ("claude-agent-acp".to_owned(), BTreeSet::new()),
    ]);
    let (shown, none) = usable_models(&catalogue, &on, None);
    assert_eq!(shown["codex-acp"]["models"], json!([{"id":"gpt-on","routeId":"a"}]));
    assert_eq!(shown["claude-agent-acp"]["models"], json!([]));
    assert_eq!(none, vec!["claude-agent-acp".to_owned(), "opencode".to_owned()]);
    let (one, _) = usable_models(&catalogue, &on, Some("codex-acp"));
    assert_eq!(one.len(), 1);
}

#[test]
fn the_assistant_cannot_change_which_models_are_on_or_use_models_that_are_off() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-on"]}));
    seed_aux(&f, "gpt-on");
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        let revisions = s["revisions"].clone();
        let routing = s["surfaces"]["routing"].clone();
        assert_eq!(routing["engines"]["codex-acp"]["enabled"], json!(["gpt-on"]));
        let validate = |surface: &str, value: Value| {
            call(handler, "validate_configuration", json!({"surfaces":{surface:value}})).1
        };
        let refused = |r: &Value, code: &str, needle: &str| {
            assert_eq!(r["valid"], false, "{r}");
            assert_eq!(r["surfaces"][0]["code"], code, "{r}");
            assert!(r["surfaces"][0]["reason"].as_str().unwrap().contains(needle), "{r}");
        };
        // Switching a model on (or off) is the owner's.
        let mut more = routing.clone();
        more["engines"]["codex-acp"]["enabled"] = json!(["gpt-on", "gpt-off"]);
        refused(&validate("routing", more.clone()), "enabled_models_are_the_owners", "codex-acp/gpt-off");
        let mut fewer = routing.clone();
        fewer["engines"]["codex-acp"]["enabled"] = json!([]);
        refused(&validate("routing", fewer), "enabled_models_are_the_owners", "codex-acp/gpt-on");
        // Apply refuses it too, and writes nothing.
        let (error, r) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Try.","surfaces":{"routing":more},"based_on":revisions}),
        );
        assert!(error);
        assert_eq!(r["code"], "enabled_models_are_the_owners");
        // References to a model that is off.
        let mut auto = routing.clone();
        auto["engines"]["codex-acp"]["auto"] = json!(["gpt-off"]);
        refused(&validate("routing", auto), "model_not_switched_on", "codex-acp/gpt-off");
        let mut tiers = routing.clone();
        tiers["engines"]["codex-acp"]["tiers"] = json!({"gpt-off":["standard"]});
        refused(&validate("routing", tiers), "model_not_switched_on", "gpt-off");
        let mut pin = routing.clone();
        pin["pins"] = json!({"review":{"engine":"claude-agent-acp","model":"opus","effort":null}});
        refused(&validate("routing", pin), "model_not_switched_on", "claude-agent-acp/opus");
        let mut coordinator = routing.clone();
        coordinator["coordinatorModels"] = json!([{"engine":"codex-acp","model":"gpt-off","tiers":{"standard":["low","high"]}}]);
        refused(&validate("routing", coordinator), "model_not_switched_on", "codex-acp/gpt-off");
        refused(
            &validate("auxiliary_models", json!({"commit":{"engine":"codex-acp","model":"gpt-off","effort":"low"}})),
            "model_not_switched_on",
            "commit auxiliary",
        );
        refused(
            &validate("user_defaults", json!({"coordinator":{"engine":"codex-acp","model":"gpt-off","parameters":{}}})),
            "model_not_switched_on",
            "default coordinator",
        );
        refused(
            &validate("model_availability", json!({"rules":[{"scope":"model","target":"codex-acp/gpt-off","maxSlots":1}]})),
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
        let (error, r) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Use gpt-on.","surfaces":whole,"based_on":revisions}),
        );
        assert!(!error, "{r}");
        assert_eq!(r["changed"], true);
        let (_, after) = call(handler, "read_settings", json!({}));
        assert_eq!(after["surfaces"]["routing"]["engines"]["codex-acp"]["enabled"], json!(["gpt-on"]));
        Ok("done".into())
    });
    let started = f.act(json!({"action":"start","goal":"balanced"})).unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
}

/// Writes the auxiliary choices straight to the owner's file, as an earlier configuration
/// would have: the fixture observes no account, so the save path cannot accept them.
fn seed_aux(f: &Fixture, model: &str) {
    let choice = json!({"engine":"codex-acp","model":model,"effort":"low"});
    let body: Map<String, Value> = AUX_JOBS.iter().map(|j| ((*j).to_owned(), choice.clone())).collect();
    let path = f.root.join("config/cortex/auxiliary-models.json");
    std::fs::write(&path, serde_json::to_vec(&Value::Object(body)).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
/// Completes a routing value for the selection: automatic, a tier, efforts, preferred work
/// and a coordinator for each model, keeping whatever the value already says.
fn fill(routing: &mut Value, models: &[&str]) {
    let engine = "codex-acp";
    for m in models {
        let auto = routing["engines"][engine]["auto"].as_array().cloned().unwrap_or_default();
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
    if !routing["coordinatorModels"].as_array().is_some_and(|a| !a.is_empty()) {
        routing["coordinatorModels"] = json!([{"engine":engine,"model":models[0],"tiers":{"standard":{"min":"low","max":"high"}}}]);
    }
}
/// Every surface of a complete first configuration, built on what read_settings returned.
fn complete(s: &Value, routing: Value, models: &[&str]) -> Value {
    let mut routing = routing;
    fill(&mut routing, models);
    let mut defaults = s["surfaces"]["user_defaults"].clone();
    defaults["autoCoordinator"] = json!({"mode":"auto","strategy":"balanced","adaptiveEscalation":true});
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
        f.act(json!({"action":"start","goal":"balanced","models":models}))
            .unwrap_err()
    };
    assert_eq!(bad(json!([{"engine":"codex-acp","id":"gpt-off"}])).code, "model_not_switched_on");
    assert!(bad(json!([{"engine":"codex-acp","id":"gpt-off"}])).message.contains("codex-acp/gpt-off"));
    assert_eq!(bad(json!([])).code, "invalid_models");
    assert_eq!(bad(json!([{"engine":"nowhere","id":"x"}])).code, "invalid_models");
    assert_eq!(bad(json!("all")).code, "invalid_models");
    assert!(f.act(json!({"action":"history"})).unwrap()["chat"]["entries"].as_array().unwrap().is_empty());
    // A selection is stored on the chat and on the entry, and told to the model as data.
    let started = f
        .act(json!({"action":"start","goal":"balanced","models":[{"engine":"codex-acp","id":"gpt-a"}]}))
        .unwrap();
    let polled = f.settled(&started);
    let one = json!([{"engine":"codex-acp","id":"gpt-a"}]);
    assert_eq!(polled["chat"]["models"], one);
    assert_eq!(polled["entry"]["models"], one);
    assert!(log.lock().unwrap()[0].2.contains("<selected_models>"));
    assert!(log.lock().unwrap()[0].2.contains("gpt-a"));
    // A follow-up keeps it; a follow-up that names models changes it.
    f.settled(&f.act(json!({"action":"send","message":"More effort."})).unwrap());
    assert_eq!(f.act(json!({"action":"history"})).unwrap()["chat"]["models"], one);
    let both = json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}]);
    let changed = f
        .act(json!({"action":"start","goal":"balanced","models":both}))
        .unwrap();
    assert_eq!(f.settled(&changed)["chat"]["models"], both);
    // Without any selection the assistant takes every switched-on model.
    let fresh = Fixture::new();
    switch_on(&fresh, json!({"codex-acp":["gpt-a","gpt-b"]}));
    fresh.model(seen(), |_| Ok("ok".into()));
    let all = fresh.act(json!({"action":"start","goal":"saving"})).unwrap();
    assert_eq!(fresh.settled(&all)["chat"]["models"], both);
}

#[test]
fn every_selected_model_must_be_engaged_and_the_rest_is_normalized() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b","gpt-c"]}));
    seed_aux(&f, "gpt-a");
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        assert_eq!(
            s["selectedModels"],
            json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}])
        );
        let routing = s["surfaces"]["routing"].clone();
        // Only the selection is offered to the model.
        let (_, listed) = call(handler, "read_models", json!({"engine":"codex-acp"}));
        let ids: Vec<&str> = listed["engines"]["codex-acp"]["models"]
            .as_array()
            .map(|m| m.iter().filter_map(|m| m["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(!ids.contains(&"gpt-c"), "{listed}");
        let validate = |value: Value| call(handler, "validate_configuration", json!({"surfaces":{"routing":value}})).1;
        // A selected model left out is refused, named, with the fields that fix it.
        let r = validate(engage(&routing, json!(["gpt-a"]), json!({"gpt-a":["deep"]}), json!({})));
        assert_eq!(r["valid"], false, "{r}");
        assert_eq!(r["surfaces"][0]["code"], "selected_models_not_engaged");
        let why = r["surfaces"][0]["reason"].as_str().unwrap();
        assert!(why.contains("codex-acp/gpt-b") && !why.contains("gpt-a"), "{why}");
        assert!(why.contains("models.codex-acp.auto"), "{why}");
        // Automatic without a tier is not engaged.
        let r = validate(engage(&routing, json!(["gpt-a", "gpt-b"]), json!({"gpt-a":["deep"]}), json!({})));
        assert!(r["surfaces"][0]["reason"].as_str().unwrap().contains("models.codex-acp.tiers.gpt-b"), "{r}");
        // An unselected switched-on model may not be engaged.
        let r = validate(engage(
            &routing,
            json!(["gpt-a", "gpt-b", "gpt-c"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"],"gpt-c":["light"]}),
            json!({}),
        ));
        assert_eq!(r["surfaces"][0]["code"], "unselected_model_engaged", "{r}");
        assert!(r["surfaces"][0]["reason"].as_str().unwrap().contains("codex-acp/gpt-c"));
        // The owner's bad shape for an unselected model: Automatic off, preferred work and tiers kept.
        let proposal = engage(
            &routing,
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"],"gpt-c":["standard"]}),
            json!({"gpt-a":{"preferredFor":["review"]},
                "gpt-c":{"preferredFor":["review"],"preferredWhen":"hard bugs","maxEffort":"high",
                    "tierEfforts":{"standard":{"min":"low","max":"high"}}}}),
        );
        let r = validate(proposal.clone());
        assert_eq!(r["valid"], true, "{r}");
        let (error, applied) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Use gpt-a and gpt-b.","surfaces":complete(&s, proposal, &["gpt-a","gpt-b"]),"based_on":s["revisions"]}),
        );
        assert!(!error, "{applied}");
        assert_eq!(
            applied["normalized"],
            json!(["codex-acp/gpt-c: cleared tiers, preferred work, preferred-when condition, tier efforts"])
        );
        let (_, after) = call(handler, "read_settings", json!({}));
        let saved = &after["surfaces"]["routing"]["engines"]["codex-acp"];
        assert_eq!(saved["auto"], json!(["gpt-a", "gpt-b"]));
        assert!(saved["tiers"].get("gpt-c").is_none(), "{saved}");
        assert_eq!(saved["policy"]["gpt-c"]["maxEffort"], "high");
        assert!(saved["policy"]["gpt-c"]["preferredFor"].is_null(), "{saved}");
        assert!(saved["policy"]["gpt-c"]["preferredWhen"].is_null(), "{saved}");
        assert_eq!(saved["policy"]["gpt-a"]["preferredFor"], json!(["review"]));
        assert_eq!(saved["enabled"], json!(["gpt-a", "gpt-b", "gpt-c"]));
        Ok("Applied.".into())
    });
    let models = json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}]);
    let started = f
        .act(json!({"action":"start","goal":"quality","models":models}))
        .unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
    assert_eq!(polled["chat"]["revisions"].as_array().unwrap().len(), 1);
}

#[test]
fn the_save_clears_the_owners_shape_and_the_assistant_never_leaves_it_behind() {
    // Automatic off with preferred work kept is what the page flags; a proposal carrying it for a
    // model that stays out is normalized, never saved as is, and the saved file validates.
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b"]}));
    seed_aux(&f, "gpt-a");
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        let routing = s["surfaces"]["routing"].clone();
        let proposal = engage(
            &routing,
            json!(["gpt-a"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({"gpt-b":{"preferredFor":["testing"]}}),
        );
        let (error, applied) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Only gpt-a.","surfaces":complete(&s, proposal, &["gpt-a"]),"based_on":s["revisions"]}),
        );
        assert!(!error, "{applied}");
        Ok("ok".into())
    });
    let models = json!([{"engine":"codex-acp","id":"gpt-a"}]);
    let started = f
        .act(json!({"action":"start","goal":"saving","models":models}))
        .unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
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
fn an_incomplete_proposal_is_refused_with_what_is_missing_and_the_prompt_demands_completeness() {
    let f = Fixture::new();
    switch_on(&f, json!({"codex-acp":["gpt-a","gpt-b"]}));
    seed_aux(&f, "gpt-a");
    let log = seen();
    f.model(log.clone(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        // The new surfaces are advertised and read.
        assert!(s["surfaces"]["mcp_policy"]["servers"].is_object(), "{s}");
        assert!(s["surfaces"]["connection_limits"]["maxConcurrentSessions"].is_object(), "{s}");
        // Routing only, models without preferred work or efforts, no coordinator: refused, itemized.
        let thin = engage(
            &s["surfaces"]["routing"],
            json!(["gpt-a", "gpt-b"]),
            json!({"gpt-a":["deep"],"gpt-b":["light"]}),
            json!({}),
        );
        let (error, r) = call(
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
        assert!(!why.contains("auxiliary_models:"), "the seeded jobs are complete: {why}");
        // A complete one (routing, availability, auxiliary jobs, defaults) is accepted and every surface shows.
        let whole = complete(&s, thin, &["gpt-a", "gpt-b"]);
        let mut whole = whole;
        whole["model_availability"] = rule();
        let (error, r) = call(
            handler,
            "apply_configuration",
            json!({"summary":"Whole.","surfaces":whole,"based_on":s["revisions"]}),
        );
        assert!(!error, "{r}");
        let surfaces: Vec<&str> = r["surfaces"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(surfaces, ["routing", "model_availability", "user_defaults"], "{r}");
        assert_eq!(r["configured"]["models"].as_array().unwrap().len(), 2);
        assert_eq!(r["configured"]["models"][0]["preferredFor"], json!(["review"]));
        // The new surfaces are checked: unknown servers and connections, out-of-range limits.
        let (_, v) = call(handler, "validate_configuration", json!({"surfaces":{
            "mcp_policy":{"servers":{"nowhere":{"network":false}}},
            "connection_limits":{"maxConcurrentSessions":{"cn_000000000001":99}}}}));
        assert_eq!(v["valid"], false);
        let code = |name: &str| v["surfaces"].as_array().unwrap().iter().find(|r| r["surface"] == name).unwrap()["code"].clone();
        assert_eq!(code("mcp_policy"), "invalid_mcp_policy", "{v}");
        assert_eq!(code("connection_limits"), "invalid_connection_limits", "{v}");
        Ok("Applied.".into())
    });
    let models = json!([{"engine":"codex-acp","id":"gpt-a"},{"engine":"codex-acp","id":"gpt-b"}]);
    let started = f
        .act(json!({"action":"start","goal":"balanced","models":models}))
        .unwrap();
    let polled = f.settled(&started);
    assert_eq!(polled["entry"]["state"], "done", "{polled}");
    assert_eq!(polled["chat"]["revisions"].as_array().unwrap().len(), 1);
    let system = &log.lock().unwrap()[0].1;
    for needle in ["COMPLETENESS RULE", "reconsidered, not preserved", "mcp_policy", "connection_limits", "preferredWhen", "auxiliary job"] {
        assert!(system.contains(needle), "{needle}");
    }
    assert!(!system.contains("Change only what the goal"), "the minimal-diff rule is gone");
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
    f.model(seen(), |handler| {
        let (_, s) = call(handler, "read_settings", json!({}));
        assert_eq!(s["surfaces"]["mcp_policy"]["servers"]["tools"]["allowedTools"], json!(["read", "write"]));
        assert!(!s.to_string().contains("secret-value") && !s.to_string().contains("/never/launch"));
        let check = |policy: Value| call(handler, "validate_configuration", json!({"surfaces":{"mcp_policy":{"servers":{"tools":policy}}}})).1;
        assert_eq!(check(json!({"enabled":false}))["surfaces"][0]["code"], "mcp_enabled_is_the_owners");
        assert_eq!(check(json!({"network":true}))["surfaces"][0]["code"], "mcp_network_is_the_owners");
        assert_eq!(check(json!({"command":"x"}))["surfaces"][0]["code"], "invalid_mcp_policy");
        let ok = check(json!({"roles":["worker"],"readOnlyTools":["read"]}));
        assert_eq!(ok["valid"], true, "{ok}");
        let (error, r) = call(handler, "apply_configuration", json!({"summary":"Review reads.",
            "surfaces":{"mcp_policy":{"servers":{"tools":{"roles":["worker"],"readOnlyTools":["read"]}}}},
            "based_on":s["revisions"]}));
        // Only a first, complete configuration may stand alone; this one is refused as incomplete.
        assert!(error);
        assert_eq!(r["code"], "configuration_incomplete");
        Ok("ok".into())
    });
    let started = f.act(json!({"action":"start","goal":"saving"})).unwrap();
    assert_eq!(f.settled(&started)["entry"]["state"], "done");
    let saved = std::fs::read_to_string(&registry).unwrap();
    assert!(saved.contains("secret-value") && saved.contains("/never/launch"), "untouched: {saved}");
}

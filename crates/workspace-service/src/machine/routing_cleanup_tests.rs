use super::*;
use crate::native_routes::RouteEnvironment;
use std::path::PathBuf;

const C: &str = "claude-agent-acp";
const O: &str = "opencode";

struct Rig {
    root: PathBuf,
    folder: PathBuf,
    config: crate::Config,
    env: RouteEnvironment,
}

impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("cw-routing-cleanup-{}", settings_id()));
        let folder = root.join("config/cortex");
        crate::local::private_tree(&folder).unwrap();
        let env = RouteEnvironment {
            home: root.clone(),
            state: root.join("state"),
            config: root.join("config"),
            routing_override: None,
        };
        let mut launch = crate::LaunchSpec::bare();
        launch.dev_config = Some(env.config.clone());
        let config = crate::Config {
            runtime_dir: root.join("runtime"),
            state_dir: env.state.clone(),
            allowed_root: root.clone(),
            launch,
            request_timeout: std::time::Duration::from_secs(5),
            shutdown_timeout: std::time::Duration::from_secs(1),
            event_capacity: 32,
        };
        Self {
            root,
            folder,
            config,
            env,
        }
    }

    fn put(&self, file: &str, value: &Value) {
        write::replace(&self.folder.join(file), &pretty(value)).unwrap();
    }

    fn get(&self, file: &str) -> Value {
        load(read(&self.folder, file).unwrap().as_deref()).unwrap()
    }

    fn bytes(&self, file: &str) -> Option<Vec<u8>> {
        read(&self.folder, file).unwrap()
    }

    fn section_tokens(&self) -> Value {
        json!({
            "routing": write::token(self.bytes(ROUTING).as_deref()),
            "user_defaults": write::token(self.bytes(DEFAULTS).as_deref()),
            "mcp_servers": write::token(self.bytes("mcp-servers.json").as_deref()),
            "connections": write::token(self.bytes("connections.json").as_deref()),
        })
    }

    fn profile(&self, verb: &str, name: &str) -> Result<Value> {
        super::super::config_action::action(
            &self.config,
            &json!({
                "action":"profile","verb":verb,"name":name,
                "expected_revision":write::token(self.bytes(PROFILES).as_deref()),
                "expected_revisions":self.section_tokens()
            }),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
    }

    fn save_routing(&self, value: &Value, revision: &str) -> Result<Value> {
        write::user_routing::save(
            &self.config,
            &self.env,
            &json!({
                "surface":"routing","value":value,"tokens":{"routing":revision}
            }),
        )
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn candidates() -> Value {
    json!([
        {"engine":C,"model":"fable","tiers":{"flagship":{"min":"medium","max":"high"}}},
        {"engine":C,"model":"opus","tiers":{"flagship":{"min":"medium","max":"high"}}}
    ])
}

/// One qualified Claude account, so a replacement Claude coordinator is a
/// route dispatch can actually use.
fn claude_account(rig: &Rig) {
    let mut records = serde_json::Map::new();
    records.insert(A1.into(), connection(A1, C));
    rig.put(
        "connections.json",
        &json!({"schema_version":1,"connections":records,
            "override_history":{},"auto_connect_disabled":[]}),
    );
}

fn settings(rig: &Rig) {
    claude_account(rig);
    rig.put(ROUTING, &json!({
        "model_policy_version":2, "providers":[C], "enabled":{(C):["fable","opus"]},
        "models":{(C):{"auto":["fable","opus"],"tiers":{"fable":"flagship","opus":"flagship"},
            "policy":{"fable":{"preferred_for":["planning"]},"opus":{"preferred_for":["review"]}}}},
        "pin":{"review":"claude-agent-acp/fable:high"},
        "auto_allow":["claude-agent-acp/fable","claude-agent-acp/*"],
        "quota_windows":{(C):[{"window":"seven_day_fable","models":["fable"]},{"window":"shared","models":null},
            {"window":"weekly","models":["fable","opus"]}]},
        "coordinator_models":candidates(),"engine_affinity":{"review":C}
    }));
    rig.put(
        DEFAULTS,
        &json!({"defaults":{"coordinator":{"engine":C,"model":"fable",
        "parameters":{"thought_level":"high"}},"language":"en"}}),
    );
    rig.put(
        AUXILIARY,
        &json!({"title":{"engine":C,"model":"fable","effort":"medium"},
        "commit":{"engine":C,"model":"opus","effort":"medium"}}),
    );
    rig.put(
        AVAILABILITY,
        &json!({"rules":[{"scope":"provider","target":C,"unlimited":true},
        {"scope":"model","target":"claude-agent-acp/fable","unlimited":true}]}),
    );
}

fn editor() -> Value {
    json!({
        "version":2, "providers":[C],
        "engines":{(C):{"enabled":["opus"],"auto":["fable","opus"],
            "tiers":{"fable":["flagship"],"opus":["flagship"]},
            "policy":{"fable":{"preferredFor":["planning"]},"opus":{"preferredFor":["review"]}},
            "quota":[{"window":"seven_day_fable","models":["fable"]},{"window":"shared","models":null},
                {"window":"weekly","models":["fable","opus"]}]}},
        "pins":{"review":{"engine":C,"model":"fable","effort":"high"}},
        "autoAllow":["claude-agent-acp/fable","claude-agent-acp/*"],
        "coordinatorModels":candidates(),"affinity":{"review":C}
    })
}

#[test]
fn routing_cleanup_owner_editor_purges_all_profiles_and_does_not_restore_links() {
    let rig = Rig::new();
    settings(&rig);
    rig.profile("create", "infinity").unwrap();
    rig.profile("create", "separate").unwrap();
    rig.profile("activate", "infinity").unwrap();

    let historical = rig.folder.join("profile-snapshots");
    crate::local::private_tree(&historical).unwrap();
    let immutable = historical.join("immutable.json");
    write::replace(&immutable, &rig.bytes(PROFILES).unwrap()).unwrap();
    let immutable_before = std::fs::read(&immutable).unwrap();

    let original = write::token(rig.bytes(ROUTING).as_deref());
    let saved = rig.save_routing(&editor(), &original).unwrap();
    assert_eq!(saved["profile"]["state"], "in_sync");
    let row = &saved["modelCleanup"]["models"][0];
    assert_eq!(row["engine"], C);
    assert_eq!(row["model"], "fable");
    assert_eq!(row["profiles"], json!(["infinity", "separate"]));
    assert!(row["count"].as_u64().unwrap() >= 20);
    assert_eq!(notices(&rig.folder).unwrap()[0], saved["modelCleanup"]);
    for file in [ROUTING, PROFILES, DEFAULTS, AUXILIARY, AVAILABILITY] {
        assert!(!rig.get(file).to_string().contains("fable"), "{file}");
    }
    assert_eq!(rig.get(ROUTING)["models"][C]["auto"], json!(["opus"]));
    assert_eq!(
        rig.get(ROUTING)["auto_allow"],
        json!(["claude-agent-acp/*"])
    );
    assert_eq!(rig.get(ROUTING)["engine_affinity"]["review"], C);
    assert_eq!(
        rig.get(ROUTING)["quota_windows"][C],
        json!([
            {"window":"shared","models":null},{"window":"weekly","models":["opus"]}
        ])
    );
    assert_eq!(
        rig.get(DEFAULTS)["defaults"]["coordinator"],
        json!({"engine":C,"model":"opus","parameters":{}})
    );
    assert_eq!(std::fs::read(immutable).unwrap(), immutable_before);
    assert_eq!(
        rig.save_routing(&editor(), &original).unwrap_err().code,
        "revision_conflict"
    );
    let before = rig.bytes(PROFILES);
    rig.profile("activate", "separate").unwrap();
    let revision = write::token(rig.bytes(ROUTING).as_deref());
    let mut again = editor();
    again["engines"][C]["enabled"] = json!(["fable", "opus"]);
    again["engines"][C]["auto"] = json!(["opus"]);
    again["engines"][C]["tiers"] = json!({"opus":["flagship"]});
    again["engines"][C]["policy"] = json!({"opus":{"preferredFor":["review"]}});
    again["engines"][C]["quota"] = rig.get(ROUTING)["quota_windows"][C].clone();
    again["pins"] = json!({});
    again["autoAllow"] = json!(["claude-agent-acp/*"]);
    again["coordinatorModels"] = rig.get(ROUTING)["coordinator_models"].clone();
    let enabled = rig.save_routing(&again, &revision).unwrap();
    assert!(enabled.get("modelCleanup").is_none());
    assert_eq!(rig.get(ROUTING)["enabled"][C], json!(["fable", "opus"]));
    assert_eq!(rig.get(ROUTING)["models"][C]["auto"], json!(["opus"]));
    assert_ne!(
        rig.bytes(PROFILES),
        before,
        "activation changed selection metadata"
    );
    assert!(!rig.get(PROFILES).to_string().contains("fable"));
}

#[test]
fn routing_cleanup_authoritative_inventory_removes_only_dead_namespaces() {
    let rig = Rig::new();
    rig.put(
        ROUTING,
        &json!({
            "enabled":{(O):["live/kept","strata/dropped"]},
            "models":{
                (O):{"auto":["live/*","strata/*","nexum/*","live/kept"]},
                (C):{"auto":["opus","sonnet"],"policy":{
                    "opus":{"preferred_for":["implementation","analysis"],"preferred_when":
                        "cortex-backup:implementation=opencode/strata/dropped;analysis=opencode/live/kept"},
                    "sonnet":{"preferred_when":"Free text mentioning opencode/strata/dropped."}
                }}
            },
            "auto_allow":["opencode/*","nexum/*","strata/*","opencode/live/kept"],
            "tiers":{"strata/dropped":"standard","live/kept":"standard"}
        }),
    );
    rig.put(
        PROFILES,
        &json!({"format":1,"profiles":{"infinity":{
        "description":"Existing owner profile","rules":rig.get(ROUTING)}}}),
    );
    let _lock = write::owner_lock(&rig.folder).unwrap();
    let before = rig.bytes(ROUTING);
    let mut reply = json!({});
    finish_refresh(&rig.folder, Models::new(), Exposure::new(), &mut reply).unwrap();
    assert_eq!(
        rig.bytes(ROUTING),
        before,
        "no complete observation is not deletion"
    );
    assert_eq!(reply, json!({}));

    let inventory = BTreeMap::from([(O.to_owned(), BTreeSet::from(["live/kept".into()]))]);
    finish_refresh(&rig.folder, inventory.clone(), Exposure::new(), &mut reply).unwrap();
    let active = rig.get(ROUTING);
    assert_eq!(active["models"][O]["auto"], json!(["live/*", "live/kept"]));
    assert_eq!(
        active["auto_allow"],
        json!(["opencode/*", "opencode/live/kept"])
    );
    assert_eq!(active["enabled"][O], json!(["live/kept"]));
    assert_eq!(
        active["models"][C]["policy"]["opus"]["preferred_when"],
        "cortex-backup:analysis=opencode/live/kept"
    );
    assert_eq!(
        active["models"][C]["policy"]["sonnet"]["preferred_when"],
        "Free text mentioning opencode/strata/dropped."
    );
    assert_eq!(rig.get(PROFILES)["profiles"]["infinity"]["rules"], active);
    assert_eq!(rig.get(PROFILES)["format"], 1);
    let notice = reply["modelCleanup"].clone();
    assert_eq!(notice["models"].as_array().unwrap().len(), 3);
    let before = rig.bytes(STATE);
    let mut again = json!({});
    finish_refresh(&rig.folder, inventory, Exposure::new(), &mut again).unwrap();
    assert_eq!(again, json!({}));
    assert_eq!(rig.bytes(STATE), before);
}

#[test]
fn routing_cleanup_profile_entrypoints_use_evidence_not_local_selection() {
    let rig = Rig::new();
    settings(&rig);
    rig.profile("create", "infinity").unwrap();
    let mut second = rig.get(PROFILES)["profiles"]["infinity"].clone();
    second["settings"]["routing"]["enabled"][C] = json!(["opus"]);
    let mut stored = rig.get(PROFILES);
    stored["profiles"]["secondary"] = second;
    rig.put(PROFILES, &stored);
    rig.profile("activate", "secondary").unwrap();
    assert!(
        rig.get(PROFILES)["profiles"]["infinity"]["settings"]["routing"]["enabled"][C]
            .as_array()
            .unwrap()
            .contains(&json!("fable"))
    );
    rig.profile("activate", "infinity").unwrap();

    let state = State {
        disabled: BTreeMap::from([(C.into(), BTreeSet::from(["fable".into()]))]),
        ..State::default()
    };
    rig.put(STATE, &serde_json::to_value(state).unwrap());
    assert!(rig
        .profile("save", "infinity")
        .unwrap()
        .get("modelCleanup")
        .is_some());
    assert!(!rig.get(PROFILES).to_string().contains("fable"));
    settings(&rig);
    let created = rig.profile("create", "third").unwrap();
    assert_eq!(created["modelCleanup"]["models"][0]["model"], "fable");
    assert!(!rig.get(PROFILES).to_string().contains("fable"));

    settings(&rig);
    let activated = rig.profile("activate", "infinity").unwrap();
    assert_eq!(activated["modelCleanup"]["models"][0]["model"], "fable");
    assert_eq!(activated["state"], "in_sync");
    assert_eq!(notices(&rig.folder).unwrap().len(), 3);
}

#[test]
fn routing_cleanup_journal_preflight_and_restart_resume_exact_committed_bytes() {
    let rig = Rig::new();
    settings(&rig);
    let routing = rig.bytes(ROUTING).unwrap();
    let defaults = rig.bytes(DEFAULTS).unwrap();
    let new_route = pretty(&json!({"enabled":{(C):["opus"]}}));
    let new_defaults = pretty(&json!({"defaults":{"language":"en"}}));
    let mut transaction = Transaction::default();
    transaction.add(ROUTING, Some(&routing), new_route.clone());
    transaction.add(DEFAULTS, None, new_defaults.clone());
    assert_eq!(
        transaction.commit(&rig.folder).unwrap_err().code,
        "revision_conflict"
    );
    assert_eq!(rig.bytes(ROUTING).unwrap(), routing);
    assert_eq!(rig.bytes(DEFAULTS).unwrap(), defaults);
    assert!(rig.bytes(JOURNAL).is_none());

    let mut transaction = Transaction::default();
    transaction.add(ROUTING, Some(&routing), new_route.clone());
    transaction.add(DEFAULTS, Some(&defaults), new_defaults.clone());
    for (step, body) in &transaction.changes {
        write::replace(&rig.folder.join(stage(&step.file)), body).unwrap();
    }
    write::replace(
        &rig.folder.join(JOURNAL),
        &serde_json::to_vec(
            &transaction
                .changes
                .iter()
                .map(|(step, _)| step)
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    )
    .unwrap();
    let error = install(&rig.folder, |file, body| {
        if file.ends_with(DEFAULTS) {
            return Err(invalid());
        }
        write::replace(file, body)
    })
    .unwrap_err();
    assert_eq!(error.code, "machine_outcome_unknown");
    assert_eq!(rig.bytes(ROUTING), Some(new_route.clone()));
    assert_eq!(rig.bytes(DEFAULTS), Some(defaults));
    assert!(notices(&rig.folder).is_err());
    startup(&rig.config).unwrap();
    assert_eq!(rig.bytes(ROUTING), Some(new_route));
    assert_eq!(rig.bytes(DEFAULTS), Some(new_defaults));
    assert!(rig.bytes(JOURNAL).is_none());
    startup(&rig.config).unwrap();
}

#[test]
fn routing_cleanup_does_not_inherit_removed_last_coordinator() {
    let rig = Rig::new();
    settings(&rig);
    let mut routing = rig.get(ROUTING);
    routing["coordinator_models"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    rig.put(ROUTING, &routing);
    rig.profile("create", "infinity").unwrap();
    let mut form = editor();
    form.as_object_mut().unwrap().remove("coordinatorModels");
    let revision = write::token(rig.bytes(ROUTING).as_deref());
    assert_eq!(
        rig.save_routing(&form, &revision).unwrap()["profile"]["state"],
        "in_sync"
    );
    assert!(rig.get(ROUTING).get("coordinator_models").is_none());
    assert!(rig.get(DEFAULTS)["defaults"].get("coordinator").is_none());
    assert_eq!(rig.get(DEFAULTS)["defaults"]["language"], "en");
}

#[test]
fn routing_cleanup_serializes_two_writers_using_one_revision() {
    let rig = Rig::new();
    settings(&rig);
    rig.profile("create", "infinity").unwrap();
    let before = write::token(rig.bytes(ROUTING).as_deref());
    let disable = editor();
    let barrier = std::sync::Barrier::new(2);
    let outcomes = std::thread::scope(|scope| {
        let mutate = || {
            barrier.wait();
            rig.save_routing(&disable, &before)
        };
        let left = scope.spawn(mutate);
        let right = scope.spawn(mutate);
        [left.join().unwrap(), right.join().unwrap()]
    });
    let outcome = outcomes.iter().find_map(|r| r.as_ref().ok()).unwrap();
    assert_eq!(outcome["modelCleanup"]["models"][0]["model"], "fable");
    assert_eq!(
        outcomes.iter().find_map(|r| r.as_ref().err()).unwrap().code,
        "revision_conflict"
    );
    assert_eq!(notices(&rig.folder).unwrap().len(), 1);
    assert!(!rig.get(PROFILES).to_string().contains("fable"));
}

#[test]
fn routing_cleanup_stage_refusal_keeps_live_files_and_conflicting_target() {
    let rig = Rig::new();
    settings(&rig);
    let routing = rig.bytes(ROUTING).unwrap();
    let defaults = rig.bytes(DEFAULTS).unwrap();
    let conflict = rig.folder.join(stage(DEFAULTS));
    std::os::unix::fs::symlink(rig.folder.join(DEFAULTS), &conflict).unwrap();
    let mut tx = Transaction::default();
    tx.add(
        ROUTING,
        Some(&routing),
        pretty(&json!({"enabled":{(C):["opus"]}})),
    );
    tx.add(
        DEFAULTS,
        Some(&defaults),
        pretty(&json!({"defaults":{"language":"en"}})),
    );
    let _lock = write::owner_lock(&rig.folder).unwrap();
    assert_eq!(tx.commit(&rig.folder).unwrap_err().code, "unsafe_storage");
    assert_eq!(rig.bytes(ROUTING), Some(routing));
    assert_eq!(rig.bytes(DEFAULTS), Some(defaults));
    assert!(rig.bytes(JOURNAL).is_none());
    assert!(rig.bytes(&stage(ROUTING)).is_none());
    assert!(conflict
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
}

// ---- First start: explicit disables made before any event was recorded ----

/// Old state: profiles `infinity` (applied, active) and `separate`, then the
/// pre-upgrade Settings → Models editor switched `fable` off by rewriting only
/// the machine `enabled` list. No cleanup state exists and `fable` is still
/// advertised by its provider.
fn pre_upgrade(rig: &Rig) {
    settings(rig);
    rig.profile("create", "infinity").unwrap();
    rig.profile("create", "separate").unwrap();
    rig.profile("activate", "infinity").unwrap();
    assert!(rig.bytes(STATE).is_none());
    disable_fable_like_old_editor(rig);
}

fn disable_fable_like_old_editor(rig: &Rig) {
    let mut routing = rig.get(ROUTING);
    routing["enabled"][C] = json!(["opus"]);
    rig.put(ROUTING, &routing);
}

fn profile_view(rig: &Rig) -> Value {
    super::super::config_action::action(
        &rig.config,
        &json!({"action":"profile","verb":"read"}),
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    )
    .unwrap()
}

fn assert_fable_gone_everywhere(rig: &Rig) {
    for file in [ROUTING, PROFILES, DEFAULTS, AUXILIARY, AVAILABILITY] {
        assert!(!rig.get(file).to_string().contains("fable"), "{file}");
    }
    let routing = rig.get(ROUTING);
    assert_eq!(routing["enabled"][C], json!(["opus"]));
    assert_eq!(routing["models"][C]["auto"], json!(["opus"]));
    assert_eq!(
        routing["quota_windows"][C],
        json!([{"window":"shared","models":null},{"window":"weekly","models":["opus"]}])
    );
    // The default coordinator falls back to the next valid candidate.
    assert_eq!(
        rig.get(DEFAULTS)["defaults"]["coordinator"],
        json!({"engine":C,"model":"opus","parameters":{}})
    );
    let profiles = rig.get(PROFILES);
    for name in ["infinity", "separate"] {
        let rules = &profiles["profiles"][name]["settings"]["routing"];
        assert_eq!(rules["enabled"][C], json!(["opus"]), "{name}");
        assert_eq!(rules["models"][C]["auto"], json!(["opus"]), "{name}");
        assert!(rules["models"][C]["policy"]["opus"].is_object(), "{name}");
    }
    let state: Value = serde_json::from_slice(&rig.bytes(STATE).unwrap()).unwrap();
    assert_eq!(state["disabled"][C], json!(["fable"]));
}

fn assert_first_start_notice(notice: &Value) {
    let row = &notice["models"][0];
    assert_eq!(notice["models"].as_array().unwrap().len(), 1);
    assert_eq!(
        (row["engine"].as_str(), row["model"].as_str()),
        (Some(C), Some("fable"))
    );
    assert_eq!(row["profiles"], json!(["infinity", "separate"]));
    assert_eq!(
        row["active"],
        json!(true),
        "active auto, tiers, pins ... held it"
    );
    assert!(row["count"].as_u64().unwrap() >= 16);
}

#[test]
fn routing_cleanup_first_start_honors_an_old_explicit_disable_without_inventory() {
    let rig = Rig::new();
    pre_upgrade(&rig);
    assert!(rig.get(ROUTING)["models"][C]["auto"]
        .as_array()
        .unwrap()
        .contains(&json!("fable")));
    assert_eq!(profile_view(&rig)["state"], "modified");

    reconcile_startup(&rig.folder).unwrap();
    assert_fable_gone_everywhere(&rig);
    // Active routing still held its own references (auto, tiers, pins, ...).
    let notices = notices(&rig.folder).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["models"][0]["model"], "fable");
    assert_eq!(
        notices[0]["models"][0]["profiles"],
        json!(["infinity", "separate"])
    );
    assert_eq!(notices[0]["models"][0]["active"], json!(true));
    // The applied profile followed the same cleanup: it is not modified.
    assert_eq!(profile_view(&rig)["state"], "in_sync");
    // This fixture drives the same synchronous reconciliation production startup
    // runs before it may queue the first catalogue observation. No background
    // writer is started here, so the commit marker is observed directly;
    // owner_lock() would recover a pending journal and hide that state.
    assert!(
        rig.bytes(JOURNAL).is_none(),
        "first-start cleanup left a commit marker"
    );

    // Idempotent: the same synchronous start changes nothing and adds no notice.
    let (routing, profiles, state) = (rig.bytes(ROUTING), rig.bytes(PROFILES), rig.bytes(STATE));
    reconcile_startup(&rig.folder).unwrap();
    assert_eq!(
        (rig.bytes(ROUTING), rig.bytes(PROFILES), rig.bytes(STATE)),
        (routing, profiles, state)
    );
    assert_eq!(super::notices(&rig.folder).unwrap().len(), 1);

    // Re-enabling restores nothing.
    let revision = write::token(rig.bytes(ROUTING).as_deref());
    let mut again = editor();
    again["engines"][C]["enabled"] = json!(["fable", "opus"]);
    again["engines"][C]["auto"] = json!(["opus"]);
    again["engines"][C]["tiers"] = json!({"opus":["flagship"]});
    again["engines"][C]["policy"] = json!({"opus":{"preferredFor":["review"]}});
    again["engines"][C]["quota"] = rig.get(ROUTING)["quota_windows"][C].clone();
    again["pins"] = json!({});
    again["autoAllow"] = json!(["claude-agent-acp/*"]);
    again["coordinatorModels"] = rig.get(ROUTING)["coordinator_models"].clone();
    let enabled = rig.save_routing(&again, &revision).unwrap();
    assert!(enabled.get("modelCleanup").is_none());
    assert_eq!(rig.get(ROUTING)["enabled"][C], json!(["fable", "opus"]));
    assert!(!rig.get(PROFILES).to_string().contains("fable"));
    assert_eq!(rig.get(ROUTING)["models"][C]["auto"], json!(["opus"]));
}

#[test]
fn routing_cleanup_first_start_complete_catalog_still_advertising_the_model() {
    let rig = Rig::new();
    pre_upgrade(&rig);
    let _lock = write::owner_lock(&rig.folder).unwrap();
    // Partial or unavailable observations are not evidence either way, but the
    // explicit disable never depended on them.
    let mut reply = json!({});
    finish_refresh(&rig.folder, Models::new(), Exposure::new(), &mut reply).unwrap();
    assert_fable_gone_everywhere(&rig);
    assert_first_start_notice(&reply["modelCleanup"]);
    drop(_lock);

    // The same input through the first complete observation, which advertises
    // fable, yields the same cleanup (rebuilt from the pre-upgrade bytes).
    let rig = Rig::new();
    pre_upgrade(&rig);
    let _lock = write::owner_lock(&rig.folder).unwrap();
    let inventory = BTreeMap::from([(
        C.to_owned(),
        BTreeSet::from(["fable".into(), "opus".into()]),
    )]);
    let mut reply = json!({});
    finish_refresh(&rig.folder, inventory.clone(), Exposure::new(), &mut reply).unwrap();
    assert_fable_gone_everywhere(&rig);
    assert_first_start_notice(&reply["modelCleanup"]);
    let state: Value = serde_json::from_slice(&rig.bytes(STATE).unwrap()).unwrap();
    assert_eq!(state["inventory"][C], json!(["fable", "opus"]));
    let before = rig.bytes(STATE);
    let mut again = json!({});
    finish_refresh(&rig.folder, inventory, Exposure::new(), &mut again).unwrap();
    assert_eq!(again, json!({}));
    assert_eq!(rig.bytes(STATE), before);
}

#[test]
fn routing_cleanup_first_start_profile_verbs_reconcile_the_old_disable() {
    let rig = Rig::new();
    pre_upgrade(&rig);
    let saved = rig.profile("save", "infinity").unwrap();
    assert_first_start_notice(&saved["modelCleanup"]);
    assert_fable_gone_everywhere(&rig);
    assert_eq!(saved["state"], "in_sync");
}

#[test]
fn routing_cleanup_first_start_keeps_a_profile_local_subset_and_manual_model() {
    let rig = Rig::new();
    settings(&rig);
    let mut routing = rig.get(ROUTING);
    routing["enabled"][C] = json!(["fable", "opus", "manual"]);
    routing["models"][C]["auto"] = json!(["fable", "opus", "manual"]);
    routing["models"][C]["tiers"]["manual"] = json!("standard");
    rig.put(ROUTING, &routing);
    rig.profile("create", "infinity").unwrap();
    // `subset` selects fewer models for itself; `manual` is valid but absent here.
    let mut stored = rig.get(PROFILES);
    let mut subset = stored["profiles"]["infinity"].clone();
    subset["settings"]["routing"]["enabled"][C] = json!(["opus"]);
    subset["settings"]["routing"]["models"][C]["auto"] = json!(["opus"]);
    stored["profiles"]["subset"] = subset;
    rig.put(PROFILES, &stored);
    let (routing, profiles) = (rig.bytes(ROUTING), rig.bytes(PROFILES));

    startup(&rig.config).unwrap();
    assert_eq!(
        (rig.bytes(ROUTING), rig.bytes(PROFILES)),
        (routing, profiles)
    );
    assert!(rig.bytes(STATE).is_none());
    assert!(rig.get(ROUTING)["models"][C]["auto"]
        .as_array()
        .unwrap()
        .contains(&json!("manual")));

    // Activating the subset writes its smaller list to the machine; that is a
    // selection, not a disable, and infinity keeps every reference.
    rig.profile("activate", "subset").unwrap();
    assert_eq!(rig.get(ROUTING)["enabled"][C], json!(["opus"]));
    let (routing, profiles) = (rig.bytes(ROUTING), rig.bytes(PROFILES));
    startup(&rig.config).unwrap();
    assert_eq!(
        (rig.bytes(ROUTING), rig.bytes(PROFILES)),
        (routing, profiles)
    );
    assert!(rig.bytes(STATE).is_none());
    let infinity = &rig.get(PROFILES)["profiles"]["infinity"]["settings"]["routing"];
    assert!(infinity["enabled"][C]
        .as_array()
        .unwrap()
        .contains(&json!("fable")));
    assert!(infinity["models"][C]["auto"]
        .as_array()
        .unwrap()
        .contains(&json!("manual")));
}

#[test]
fn routing_cleanup_first_start_preserves_old_state_without_an_authoritative_distinction() {
    // Each case changes the machine list so that the machine file differs from
    // what the applied profile last wrote, then shows nothing is deleted.
    fn preserved(rig: &Rig) {
        let (routing, profiles) = (rig.bytes(ROUTING), rig.bytes(PROFILES));
        startup(&rig.config).unwrap();
        assert_eq!(
            (rig.bytes(ROUTING), rig.bytes(PROFILES)),
            (routing, profiles)
        );
        assert!(rig.bytes(STATE).is_none());
        assert!(rig.get(PROFILES).to_string().contains("fable"));
    }
    // No applied profile (deactivated or deleted): no baseline to compare with.
    let rig = Rig::new();
    settings(&rig);
    rig.profile("create", "infinity").unwrap();
    let mut doc = rig.get(PROFILES);
    doc["active"] = Value::Null;
    doc["applied"] = Value::Null;
    rig.put(PROFILES, &doc);
    disable_fable_like_old_editor(&rig);
    preserved(&rig);

    // Pending activation: the machine file is not yet the profile's.
    let rig = Rig::new();
    pre_upgrade(&rig);
    let mut doc = rig.get(PROFILES);
    doc["pending"] =
        json!({"operation":"activate","profile":"separate","at":"2026-01-01T00:00:00Z"});
    rig.put(PROFILES, &doc);
    preserved(&rig);

    // The applied profile has no explicit list for the engine (implicit default).
    let rig = Rig::new();
    pre_upgrade(&rig);
    let mut doc = rig.get(PROFILES);
    doc["profiles"]["infinity"]["settings"]["routing"]["enabled"]
        .as_object_mut()
        .unwrap()
        .remove(C);
    rig.put(PROFILES, &doc);
    preserved(&rig);

    // The machine file has no explicit list: nothing was switched off.
    let rig = Rig::new();
    settings(&rig);
    rig.profile("create", "infinity").unwrap();
    let mut routing = rig.get(ROUTING);
    routing["enabled"].as_object_mut().unwrap().remove(C);
    rig.put(ROUTING, &routing);
    preserved(&rig);

    // Family and wildcard entries are never exact disables.
    let rig = Rig::new();
    let old = json!({
        "enabled":{(O):["live/kept","live/*"]},
        "models":{(O):{"auto":["live/*","live/kept"]}},
        "auto_allow":["opencode/live/*"]
    });
    rig.put(ROUTING, &old);
    let synced = write::token(rig.bytes(ROUTING).as_deref());
    rig.put(
        PROFILES,
        &json!({"format":1,"active":"infinity",
            "applied":{"profile":"infinity","at":"2026-01-01T00:00:00Z",
                "revisions":{"routing":synced}},
            "profiles":{"infinity":{"description":"","rules":old}}}),
    );
    let mut routing = rig.get(ROUTING);
    routing["enabled"][O] = json!(["live/kept"]);
    rig.put(ROUTING, &routing);
    let (routing, profiles) = (rig.bytes(ROUTING), rig.bytes(PROFILES));
    startup(&rig.config).unwrap();
    assert_eq!(
        (rig.bytes(ROUTING), rig.bytes(PROFILES)),
        (routing, profiles)
    );
    assert!(rig.get(PROFILES).to_string().contains("live/*"));
}

// ---- The replacement default coordinator must resolve like dispatch ----

const X: &str = "codex-acp";
const A1: &str = "cn_0000000000a1";
const A2: &str = "cn_0000000000a2";
const B1: &str = "cn_0000000000b1";

fn connection(id: &str, engine: &str) -> Value {
    json!({"id":id,"name":id,"engine":engine,"provider":engine,"auth_mode":"native_account",
        "key_kind":null,"endpoint":null,"launch_command":["/bin/true"],
        "credential_ref":{"kind":"engine_native_dir","path":format!("/cortex-test/{id}"),"owned":false},
        "approved_fingerprint":"fingerprint","state":"configured","qualified":true,
        "created_at":"2026-12-01T00:00:00.000000+00:00",
        "updated_at":"2026-12-01T00:00:00.000000+00:00","max_concurrent_sessions":4})
}

fn candidate(engine: &str, model: &str) -> Value {
    json!({"engine":engine,"model":model,"tiers":{"flagship":{"min":"medium","max":"high"}}})
}

/// Two Claude accounts and one Codex account; `fable` is the default coordinator
/// and has been switched off.
fn fallback_rig(candidates: Value) -> Rig {
    let rig = Rig::new();
    let mut records = serde_json::Map::new();
    for (id, engine) in [(A1, C), (A2, C), (B1, X)] {
        records.insert(id.into(), connection(id, engine));
    }
    rig.put(
        "connections.json",
        &json!({"schema_version":1,"connections":records,
            "override_history":{},"auto_connect_disabled":[]}),
    );
    rig.put(
        ROUTING,
        &json!({"model_policy_version":2,"providers":[C,X],
            "enabled":{(C):["fable","opus"],(X):["gpt-x"]},
            "models":{(C):{"auto":["fable","opus"]},(X):{"auto":["gpt-x"]}},
            "coordinator_models":candidates}),
    );
    rig.put(
        DEFAULTS,
        &json!({"defaults":{"coordinator":{"engine":C,"model":"fable",
            "parameters":{"thought_level":"high"}}}}),
    );
    let state = State {
        disabled: BTreeMap::from([(C.into(), BTreeSet::from(["fable".into()]))]),
        ..State::default()
    };
    rig.put(STATE, &serde_json::to_value(state).unwrap());
    rig
}

fn offered(rows: &[(&str, &[&str])]) -> Seen {
    rows.iter()
        .map(|(model, ids)| {
            (
                model.to_string(),
                ids.iter().map(|id| id.to_string()).collect(),
            )
        })
        .collect()
}

fn models_of(exposure: &Exposure) -> Models {
    exposure
        .iter()
        .map(|(engine, seen)| (engine.clone(), seen.keys().cloned().collect()))
        .collect()
}

fn coordinator_after(rig: &Rig, exposure: Exposure) -> Value {
    let _lock = write::owner_lock(&rig.folder).unwrap();
    let mut reply = json!({});
    finish_refresh(&rig.folder, models_of(&exposure), exposure, &mut reply).unwrap();
    assert_eq!(reply["modelCleanup"]["models"][0]["model"], "fable");
    rig.get(DEFAULTS)["defaults"]["coordinator"].clone()
}

#[test]
fn routing_cleanup_fallback_coordinator_skips_a_model_two_accounts_offer() {
    let rig = fallback_rig(json!([
        candidate(C, "fable"),
        candidate(C, "opus"),
        candidate(X, "gpt-x")
    ]));
    // `opus` is offered by both Claude accounts, so dispatch would refuse the
    // portable default as ambiguous; `gpt-x` resolves on its single account.
    let exposure = Exposure::from([
        (C.into(), offered(&[("fable", &[A1]), ("opus", &[A1, A2])])),
        (X.into(), offered(&[("gpt-x", &[B1])])),
    ]);
    assert_eq!(
        coordinator_after(&rig, exposure.clone()),
        json!({"engine":X,"model":"gpt-x","parameters":{}})
    );
    // Only the removed model leaves the candidate list; the skipped one stays.
    assert_eq!(
        rig.get(ROUTING)["coordinator_models"],
        json!([candidate(C, "opus"), candidate(X, "gpt-x")])
    );
    let state: Value = serde_json::from_slice(&rig.bytes(STATE).unwrap()).unwrap();
    assert_eq!(state["exposure"][C]["opus"], json!([A1, A2]));
}

#[test]
fn routing_cleanup_fallback_coordinator_takes_the_model_one_account_offers() {
    let rig = fallback_rig(json!([
        candidate(C, "fable"),
        candidate(C, "opus"),
        candidate(X, "gpt-x")
    ]));
    // Two Claude accounts exist, but `opus` is on exactly one of them.
    let exposure = Exposure::from([
        (C.into(), offered(&[("fable", &[A1]), ("opus", &[A2])])),
        (X.into(), offered(&[("gpt-x", &[B1])])),
    ]);
    assert_eq!(
        coordinator_after(&rig, exposure),
        json!({"engine":C,"model":"opus","parameters":{}})
    );
}

#[test]
fn routing_cleanup_fallback_coordinator_skips_an_engine_without_a_qualified_account() {
    // Only Claude has a connection; the first fallback names Codex, which has
    // none, so dispatch would answer `portable_coordinator_unavailable`.
    let rig = fallback_rig(json!([
        candidate(C, "fable"),
        candidate(X, "gpt-x"),
        candidate(C, "opus")
    ]));
    claude_account(&rig);
    // No complete per-connection observation: the single Claude account makes
    // `opus` unambiguous, the account-less Codex candidate is never installed.
    let _lock = write::owner_lock(&rig.folder).unwrap();
    let mut reply = json!({});
    finish_refresh(&rig.folder, Models::new(), Exposure::new(), &mut reply).unwrap();
    assert_eq!(reply["modelCleanup"]["models"][0]["model"], "fable");
    assert_eq!(
        rig.get(DEFAULTS)["defaults"]["coordinator"],
        json!({"engine":C,"model":"opus","parameters":{}})
    );
}

#[test]
fn routing_cleanup_fallback_coordinator_is_not_guessed_without_observation() {
    let rig = fallback_rig(json!([candidate(C, "fable"), candidate(C, "opus")]));
    // No complete per-connection observation and two Claude accounts: the
    // account cannot be told, so no default is installed and the list stays.
    let _lock = write::owner_lock(&rig.folder).unwrap();
    let mut reply = json!({});
    finish_refresh(&rig.folder, Models::new(), Exposure::new(), &mut reply).unwrap();
    assert_eq!(reply["modelCleanup"]["models"][0]["model"], "fable");
    assert!(rig.get(DEFAULTS)["defaults"].get("coordinator").is_none());
    assert_eq!(
        rig.get(ROUTING)["coordinator_models"],
        json!([candidate(C, "opus")])
    );
}

#[test]
fn routing_cleanup_snapshot_fences_publication_and_preserves_abandoned_journal() {
    use cortex_core::store::locks::AccessLock;
    use std::time::Duration;
    let rig = Rig::new();
    let lock = rig.folder.join("connections.lock");
    let mut calls = 0;
    snapshot(&rig.folder, Duration::ZERO, || {
        calls += 1;
        if calls == 1 {
            // The first publication creates its lock mid-read.
            let _writer = write::owner_lock(&rig.folder)?;
            rig.put(JOURNAL, &json!([]));
            assert_eq!(
                snapshot(&rig.folder, Duration::ZERO, || notices(&rig.folder))
                    .unwrap_err()
                    .code,
                "machine_busy"
            );
            let pending = notices(&rig.folder);
            clear(&rig.folder, JOURNAL)?;
            return pending;
        }
        assert!(AccessLock::acquire(&lock, false, true, Duration::ZERO).is_err());
        let _reader = AccessLock::acquire(&lock, false, false, Duration::ZERO).unwrap();
        notices(&rig.folder)
    })
    .unwrap();
    assert_eq!(calls, 2);
    rig.put(JOURNAL, &json!([]));
    let before = rig.bytes(JOURNAL).unwrap();
    assert_eq!(
        snapshot(&rig.folder, Duration::ZERO, || notices(&rig.folder))
            .unwrap_err()
            .code,
        "machine_outcome_unknown"
    );
    assert_eq!(rig.bytes(JOURNAL).unwrap(), before);
}

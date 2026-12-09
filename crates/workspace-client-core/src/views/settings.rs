//! The values of the Orchestration settings' Defaults page (orch-defaults.tsx), read
//! from a machine's `config.read` reply. Only the parts a native page shows are read:
//! the coordinator (its model, effort and Auto routing), the coordinator list, the
//! language of replies and what new tasks start with. The words follow the webview
//! (`@cortex/workspace-domain` catalog.ts, routing-rules.ts, orch-defaults.tsx).

use serde_json::Value;

/// One choice of a segmented setting: its saved value and its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingChoice {
    pub id: &'static str,
    pub label: &'static str,
}

const fn choice(id: &'static str, label: &'static str) -> SettingChoice {
    SettingChoice { id, label }
}

/// catalog.ts `ENGINES`: the engine keys and their names.
pub const ENGINES: [SettingChoice; 3] = [
    choice("claude-agent-acp", "Claude"),
    choice("codex-acp", "Codex"),
    choice("opencode", "OpenCode"),
];
/// catalog.ts `EFFORT_LEVELS` with `EFFORT_LABELS`.
pub const EFFORT_LEVELS: [SettingChoice; 5] = [
    choice("low", "Low"),
    choice("medium", "Medium"),
    choice("high", "High"),
    choice("xhigh", "Extra high"),
    choice("max", "Max"),
];
/// The Language row (`LANGUAGES`, Auto said as Automatic).
pub const LANGUAGES: [SettingChoice; 3] = [
    choice("auto", "Automatic"),
    choice("en", "English"),
    choice("ru", "Russian"),
];
/// The Access mode row (`ACCESS_MODES`).
pub const ACCESS_MODES: [SettingChoice; 3] = [
    choice("development", "Development"),
    choice("guarded", "Guarded"),
    choice("auto", "Auto"),
];
/// The Auto routing row: Off, then `STRATEGIES` (auto-route.ts).
pub const AUTO_ROUTING: [SettingChoice; 4] = [
    choice("off", "Off"),
    choice("fast", "Fast"),
    choice("balanced", "Balanced"),
    choice("quality", "Quality"),
];
/// The Checkout for new tasks row.
pub const CHECKOUTS: [SettingChoice; 2] = [
    choice("worktree", "Worktree"),
    choice("main", "Project folder"),
];
/// orch-coordinator.tsx `CATEGORY_LABELS`, in `TIERS` order.
pub const CATEGORIES: [SettingChoice; 4] = [
    choice("flagship", "Frontier"),
    choice("deep", "Deep"),
    choice("standard", "Standard"),
    choice("light", "Light"),
];

/// `engineLabel`: an unknown engine is said by its key.
pub fn engine_label(id: &str) -> String {
    ENGINES
        .iter()
        .find(|e| e.id == id)
        .map_or_else(|| id.to_owned(), |e| e.label.to_owned())
}

/// `effortLabel`: an unknown level is said as it is saved.
pub fn effort_label(id: &str) -> String {
    EFFORT_LEVELS
        .iter()
        .find(|e| e.id == id)
        .map_or_else(|| id.to_owned(), |e| e.label.to_owned())
}

/// `plainModel`: the engine alias `default` gets its words.
pub fn plain_model(id: &str) -> String {
    if id.eq_ignore_ascii_case("default") {
        "Default (engine alias)".into()
    } else {
        id.to_owned()
    }
}

/// The default coordinator (`user_defaults.coordinator`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorDefault {
    pub engine: String,
    pub model: String,
    /// `modelLabel`: the catalogue's name, else the plain model id.
    pub model_label: String,
    pub engine_label: String,
    pub effort: String,
    /// The levels the Effort row offers, in order.
    pub efforts: Vec<String>,
    /// False when the catalogue reports no levels and the general list stands in.
    pub efforts_observed: bool,
}

/// Auto as the coordinator of new tasks (`user_defaults.autoCoordinator`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRoutingDefault {
    pub strategy: String,
    pub adaptive_escalation: bool,
}

/// One model of Coordinator models with the categories it coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorModel {
    pub label: String,
    pub categories: Vec<&'static str>,
}

/// What the Defaults page shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultsSettings {
    pub coordinator: Option<CoordinatorDefault>,
    pub auto_routing: Option<AutoRoutingDefault>,
    /// None: the profile has no coordinator list (any model with a tier may coordinate).
    pub coordinator_models: Option<Vec<CoordinatorModel>>,
    pub language: String,
    pub mode: String,
    pub checkout: String,
    /// The model of an exact default route, when one is set.
    pub route_model: Option<String>,
    /// Settings files that do not exist yet (`files.missing`).
    pub missing_files: Vec<String>,
    /// The active profile's name (`config.active` among `config.profiles`); None when
    /// no profile is active.
    pub active_profile: Option<String>,
}

impl DefaultsSettings {
    /// No coordinator, no Auto routing and no exact route: new tasks have nothing to
    /// start with (orch-defaults.tsx Status: "No coordinator is chosen.").
    pub fn unbound(&self) -> bool {
        self.coordinator.is_none() && self.auto_routing.is_none() && self.route_model.is_none()
    }
}

/// The Status row's and the Needs attention line's words when nothing is chosen.
pub const NO_COORDINATOR: &str = "No coordinator is chosen.";

/// Why a reply could not be read as settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsReadError {
    /// The reply has no `config.surfaces.user_defaults` object.
    NoDefaults,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// The catalogue's entry for one model of one engine.
fn catalogue_model<'a>(config: &'a Value, engine: &str, model: &str) -> Option<&'a Value> {
    config
        .pointer(&format!(
            "/catalogue/{}/models",
            engine.replace('~', "~0").replace('/', "~1")
        ))
        .and_then(Value::as_array)?
        .iter()
        .find(|row| text(row, "id") == Some(model))
}

fn model_label(config: &Value, engine: &str, model: &str) -> String {
    catalogue_model(config, engine, model)
        .and_then(|row| text(row, "label"))
        .filter(|label| !label.is_empty())
        .map_or_else(|| plain_model(model), str::to_owned)
}

/// Reads the Defaults page's values from a `config.read` reply (`{config: {...}}`).
pub fn defaults_settings(read: &Value) -> Result<DefaultsSettings, SettingsReadError> {
    let config = &read["config"];
    let defaults = config
        .pointer("/surfaces/user_defaults")
        .filter(|value| value.is_object())
        .ok_or(SettingsReadError::NoDefaults)?;
    let coordinator = defaults
        .get("coordinator")
        .filter(|c| c.is_object())
        .and_then(|c| {
            let engine = text(c, "engine")?.to_owned();
            let model = text(c, "model")?.to_owned();
            let reported: Vec<String> = catalogue_model(config, &engine, &model)
                .and_then(|row| row.get("efforts"))
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let efforts_observed = !reported.is_empty();
            let efforts = if efforts_observed {
                reported
            } else {
                EFFORT_LEVELS.iter().map(|e| e.id.to_owned()).collect()
            };
            Some(CoordinatorDefault {
                model_label: model_label(config, &engine, &model),
                engine_label: engine_label(&engine),
                effort: text(c, "effort").unwrap_or_default().to_owned(),
                engine,
                model,
                efforts,
                efforts_observed,
            })
        });
    let auto_routing = defaults
        .get("autoCoordinator")
        .filter(|a| a.is_object())
        .map(|a| AutoRoutingDefault {
            strategy: text(a, "strategy").unwrap_or("balanced").to_owned(),
            adaptive_escalation: a["adaptiveEscalation"].as_bool().unwrap_or(true),
        });
    let coordinator_models = config
        .pointer("/surfaces/routing/coordinatorModels")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let engine = text(entry, "engine")?;
                    let model = text(entry, "model")?;
                    let tiers = entry.get("tiers").and_then(Value::as_object);
                    Some(CoordinatorModel {
                        label: model_label(config, engine, model),
                        categories: CATEGORIES
                            .iter()
                            .filter(|c| {
                                tiers.is_some_and(|t| t.get(c.id).is_some_and(|r| !r.is_null()))
                            })
                            .map(|c| c.label)
                            .collect(),
                    })
                })
                .collect()
        });
    Ok(DefaultsSettings {
        coordinator,
        auto_routing,
        coordinator_models,
        language: text(defaults, "language").unwrap_or("auto").to_owned(),
        mode: text(defaults, "mode").unwrap_or("guarded").to_owned(),
        checkout: text(defaults, "checkout").unwrap_or("main").to_owned(),
        route_model: defaults
            .get("routeDefault")
            .filter(|r| r.is_object())
            .map(|r| plain_model(text(r, "model").unwrap_or_default())),
        missing_files: config
            .pointer("/files/missing")
            .and_then(Value::as_array)
            .map(|files| {
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        active_profile: text(config, "active")
            .filter(|id| !id.is_empty())
            .map(|id| {
                config
                    .get("profiles")
                    .and_then(Value::as_array)
                    .and_then(|profiles| profiles.iter().find(|p| text(p, "id") == Some(id)))
                    .and_then(|p| text(p, "name"))
                    .unwrap_or(id)
                    .to_owned()
            }),
    })
}

/// The Coordinator models row's words (orch-defaults.tsx `listWords` and its fallbacks).
pub fn coordinator_models_words(models: Option<&[CoordinatorModel]>) -> String {
    match models {
        None => {
            "No list yet: the coordinator may use any model with a tier under Engines and models."
                .into()
        }
        Some([]) => "No model is listed, so no task can start.".into(),
        Some(models) => models
            .iter()
            .map(|m| format!("{} ({})", m.label, m.categories.join(", ")))
            .collect::<Vec<_>>()
            .join("; "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(defaults: Value) -> Value {
        json!({"config": {
            "surfaces": {"user_defaults": defaults, "routing": {}},
            "catalogue": {"claude-agent-acp": {"models": [
                {"id": "claude-opus-4", "label": "Claude Opus 4", "efforts": ["low", "medium", "high"]},
                {"id": "claude-haiku", "label": "Claude Haiku", "efforts": []}
            ]}},
            "files": {"missing": ["routing.json"]}
        }})
    }

    #[test]
    fn reads_the_coordinator_with_its_catalogue_name_and_levels() {
        let settings = defaults_settings(&read(json!({
            "coordinator": {"engine": "claude-agent-acp", "model": "claude-opus-4", "effort": "high", "parameters": {}},
            "routeDefault": null, "language": "ru", "mode": "auto", "checkout": "worktree",
        })))
        .unwrap();
        let coordinator = settings.coordinator.unwrap();
        assert_eq!(coordinator.model_label, "Claude Opus 4");
        assert_eq!(coordinator.engine_label, "Claude");
        assert_eq!(coordinator.effort, "high");
        assert_eq!(coordinator.efforts, ["low", "medium", "high"]);
        assert!(coordinator.efforts_observed);
        assert_eq!(
            (settings.language.as_str(), settings.mode.as_str()),
            ("ru", "auto")
        );
        assert_eq!(settings.checkout, "worktree");
        assert_eq!(settings.auto_routing, None);
        assert_eq!(settings.route_model, None);
        assert_eq!(settings.missing_files, ["routing.json"]);
    }

    #[test]
    fn an_unobserved_model_gets_the_general_levels_and_its_plain_id() {
        let settings = defaults_settings(&read(json!({
            "coordinator": {"engine": "codex-acp", "model": "default", "effort": "", "parameters": {}},
        })))
        .unwrap();
        let coordinator = settings.coordinator.unwrap();
        assert_eq!(coordinator.model_label, "Default (engine alias)");
        assert_eq!(coordinator.engine_label, "Codex");
        assert!(!coordinator.efforts_observed);
        assert_eq!(
            coordinator.efforts,
            ["low", "medium", "high", "xhigh", "max"]
        );
        // The service's own fallbacks for a file without these values.
        assert_eq!(settings.language, "auto");
        assert_eq!(settings.mode, "guarded");
        assert_eq!(settings.checkout, "main");
        let empty = defaults_settings(&read(json!({
            "coordinator": {"engine": "claude-agent-acp", "model": "claude-haiku", "effort": "low"},
        })))
        .unwrap();
        assert!(
            !empty.coordinator.unwrap().efforts_observed,
            "an empty list is not an observation"
        );
    }

    #[test]
    fn auto_routing_route_and_coordinator_list() {
        let mut reply = read(json!({
            "coordinator": null,
            "autoCoordinator": {"mode": "auto", "strategy": "quality", "adaptiveEscalation": false},
            "routeDefault": {"routeId": "r1", "connectionId": "c1", "model": "gpt-5", "parameters": {}},
        }));
        reply["config"]["surfaces"]["routing"]["coordinatorModels"] = json!([
            {"engine": "claude-agent-acp", "model": "claude-opus-4",
             "tiers": {"deep": {"min": "high", "max": "max"}, "flagship": {"min": "high", "max": "max"}}}
        ]);
        let settings = defaults_settings(&reply).unwrap();
        assert_eq!(settings.coordinator, None);
        assert_eq!(
            settings.auto_routing,
            Some(AutoRoutingDefault {
                strategy: "quality".into(),
                adaptive_escalation: false
            })
        );
        assert_eq!(settings.route_model.as_deref(), Some("gpt-5"));
        let models = settings.coordinator_models.unwrap();
        assert_eq!(
            coordinator_models_words(Some(&models)),
            "Claude Opus 4 (Frontier, Deep)"
        );
        assert_eq!(
            coordinator_models_words(Some(&[])),
            "No model is listed, so no task can start."
        );
        assert!(coordinator_models_words(None).starts_with("No list yet"));
    }

    #[test]
    fn the_active_profile_and_an_unbound_coordinator() {
        let mut reply = read(json!({"coordinator": null, "routeDefault": null}));
        let none = defaults_settings(&reply).unwrap();
        assert_eq!(none.active_profile, None);
        assert!(none.unbound(), "no coordinator, no Auto and no exact route");
        reply["config"]["active"] = json!("p1");
        reply["config"]["profiles"] = json!([{"id": "p1", "name": "daily"}]);
        assert_eq!(
            defaults_settings(&reply).unwrap().active_profile.as_deref(),
            Some("daily")
        );
        let bound = defaults_settings(&read(json!({
            "coordinator": {"engine": "claude-agent-acp", "model": "claude-opus-4", "effort": "high"},
        })))
        .unwrap();
        assert!(!bound.unbound());
    }

    #[test]
    fn a_reply_without_defaults_is_not_read_as_settings() {
        assert_eq!(
            defaults_settings(&json!({})),
            Err(SettingsReadError::NoDefaults)
        );
        assert_eq!(
            defaults_settings(&json!({"config": {"surfaces": {"user_defaults": []}}})),
            Err(SettingsReadError::NoDefaults)
        );
    }

    #[test]
    fn labels_fall_back_to_the_saved_words() {
        assert_eq!(engine_label("opencode"), "OpenCode");
        assert_eq!(engine_label("other"), "other");
        assert_eq!(effort_label("xhigh"), "Extra high");
        assert_eq!(effort_label("thinking"), "thinking");
    }
}

//! What the Defaults page says about the saved coordinator, read from the raw
//! `config.read` reply as the webview works it out (orch-defaults.tsx `available`,
//! `models`, `efforts` and `bound`; workspace-domain config.ts `coordinatorEfforts`
//! and `coordinatorResolution`, routing-rules.ts `coordinatorAllowed`, catalog.ts
//! `orderedEfforts` and `resolveEffort`). The shared reader (`views::settings`) gives
//! the plain values; these are the parts that depend on the engine catalogue and the
//! routing rules, such as a saved coordinator the engines do not offer now.

use serde_json::Value;
use workspace_client_core::views::settings::{engine_label, plain_model, EFFORT_LEVELS};

/// orch-defaults.tsx Effort row: the words under the row for each case.
pub const NOT_IN_LIST: &str = "This model is not in Coordinator models: choose another model.";
pub const NO_TIER: &str = "This model has no tier in Models: choose another model.";
pub const FALLBACK_EFFORTS: &str = "Not observed: this is a general list.";
pub const REPORTED_EFFORTS: &str = "The levels this model reports.";
pub const LIST_EFFORTS: &str = "The levels of its ranges in Coordinator models.";
pub const TIER_EFFORTS: &str = "The levels its tiers allow in Models.";
/// The Status row's links (the native app opens neither page yet).
pub const FIX_IN_LIST: &str = "Fix in Coordinator models";
pub const FIX_IN_MODELS: &str = "Fix in Models";

/// The levels the engines report when the catalogue has none (`coordinatorEfforts`).
const GENERAL: [&str; 3] = ["low", "medium", "high"];

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// catalog.ts `effortRank`: an unknown level sorts after every known one.
fn rank(id: &str) -> usize {
    let id = id.to_ascii_lowercase();
    EFFORT_LEVELS
        .iter()
        .position(|level| level.id == id)
        .unwrap_or(if id == "ultra" {
            EFFORT_LEVELS.len()
        } else {
            EFFORT_LEVELS.len() + 1
        })
}

fn concrete(id: &str) -> bool {
    !["", "default", "engine_default"].contains(&id.trim().to_ascii_lowercase().as_str())
}

/// catalog.ts `orderedEfforts`: concrete levels once each, from the lowest.
pub fn ordered(ids: &[String]) -> Vec<String> {
    let mut levels: Vec<String> = Vec::new();
    for id in ids.iter().filter(|id| concrete(id)) {
        if !levels.contains(id) {
            levels.push(id.clone());
        }
    }
    levels.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    levels
}

/// catalog.ts `resolveEffort`: the saved level, else the `thought_level` parameter, else
/// medium; when the offered levels lack it, the nearest one (the lower on a tie).
pub fn resolve_effort(chosen: &str, setting: &str, offered: &[String]) -> String {
    let preferred = if concrete(chosen) {
        chosen
    } else if concrete(setting) {
        setting
    } else {
        "medium"
    };
    let levels = ordered(offered);
    if levels.is_empty() || levels.iter().any(|l| l == preferred) {
        return preferred.to_owned();
    }
    let target = match rank(preferred) {
        r if r > EFFORT_LEVELS.len() => rank("medium"),
        r => r,
    };
    let distance = |level: &String| rank(level).abs_diff(target);
    levels
        .iter()
        .fold(None::<&String>, |best, level| match best {
            Some(b) if distance(level) >= distance(b) => Some(b),
            _ => Some(level),
        })
        .cloned()
        .unwrap_or_default()
}

/// The parts of the read the coordinator rows depend on.
pub struct Rules<'a> {
    config: &'a Value,
    routing: &'a Value,
}

impl<'a> Rules<'a> {
    pub fn new(read: &'a Value) -> Self {
        let config = &read["config"];
        Self {
            config,
            routing: &config["surfaces"]["routing"],
        }
    }

    fn catalogue_model(&self, engine: &str, model: &str) -> Option<&'a Value> {
        self.config["catalogue"][engine]["models"]
            .as_array()?
            .iter()
            .find(|row| text(row, "id") == Some(model))
    }

    fn model_label(&self, engine: &str, model: &str) -> String {
        self.catalogue_model(engine, model)
            .and_then(|row| text(row, "label"))
            .filter(|label| !label.is_empty())
            .map_or_else(|| plain_model(model), str::to_owned)
    }

    /// Coordinator models, when the profile has the list.
    fn listed(&self) -> Option<&'a Vec<Value>> {
        self.routing["coordinatorModels"].as_array()
    }

    fn entry(&self, engine: &str, model: &str) -> Option<&'a Value> {
        self.listed()?
            .iter()
            .find(|c| text(c, "engine") == Some(engine) && text(c, "model") == Some(model))
    }

    fn deny(&self) -> Vec<String> {
        strings(self.routing.get("deny"))
    }

    /// `denyTokens`: the engine switched off, or a rule naming the model.
    fn denied(&self, engine: &str, model: &str) -> bool {
        let deny = self.deny();
        [
            format!("{engine}/*"),
            model.to_owned(),
            format!("{engine}/{model}"),
        ]
        .iter()
        .any(|token| deny.contains(token))
    }

    /// The engine's routing rules. A read without them (an older reply) leaves the
    /// engine's models switched on.
    fn engine(&self, engine: &str) -> Option<&'a Value> {
        self.routing.get("engines").filter(|e| e.is_object())?;
        Some(&self.routing["engines"][engine])
    }

    fn enabled(&self, engine: &str, model: &str) -> bool {
        self.engine(engine)
            .is_none_or(|e| strings(e.get("enabled")).iter().any(|id| id == model))
    }

    fn tiers(&self, engine: &str, model: &str) -> Vec<String> {
        self.engine(engine)
            .map(|e| strings(e["tiers"].get(model)))
            .unwrap_or_default()
    }

    /// `profileConstrained`: the coordinator list, or a model in a worker tier.
    fn constrained(&self) -> bool {
        self.listed().is_some()
            || self.routing["engines"].as_object().is_some_and(|engines| {
                engines.values().any(|e| {
                    e["tiers"].as_object().is_some_and(|t| {
                        t.values()
                            .any(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    })
                })
            })
    }

    /// orch-defaults.tsx `available`: the engine is connected, its catalogue offers the
    /// model, the model is switched on and no rule refuses it. A read without the setup
    /// states leaves the connection out of it.
    pub fn available(&self, engine: &str, model: &str) -> bool {
        let setup = &self.config["setup"];
        let connected = !setup.is_object() || text(&setup[engine], "status") == Some("connected");
        connected
            && self.config["catalogue"][engine]["failed"].as_bool() != Some(true)
            && self.catalogue_model(engine, model).is_some()
            && self.enabled(engine, model)
            && !self.denied(engine, model)
    }

    /// The Model pick's words: the model's name, or, for a saved model the engines do not
    /// offer now (left out of the pick's options), the saved `engine|model` value itself.
    pub fn pick_label(&self, engine: &str, model: &str) -> String {
        if self.available(engine, model) {
            self.model_label(engine, model)
        } else {
            format!("{engine}|{model}")
        }
    }

    /// routing-rules.ts `rangeLevels`.
    fn range_levels(range: &Value, levels: &[String]) -> Vec<String> {
        let (Some(min), Some(max)) = (text(range, "min"), text(range, "max")) else {
            return Vec::new();
        };
        if !levels.iter().any(|l| l == min) || !levels.iter().any(|l| l == max) {
            return Vec::new();
        }
        levels
            .iter()
            .filter(|l| rank(l) >= rank(min) && rank(l) <= rank(max))
            .cloned()
            .collect()
    }

    /// routing-rules.ts `coordinatorAllowed`: None when nothing narrows the choice; empty
    /// when the model is outside the profile. Without a coordinator list a model with a
    /// worker tier keeps every level it offers (the webview narrows these further by the
    /// model's effort policy, which the Defaults page never shows on its own).
    fn allowed(&self, engine: &str, model: &str, offered: &[String]) -> Option<Vec<String>> {
        if !self.constrained() {
            return None;
        }
        if !self.enabled(engine, model) || self.denied(engine, model) {
            return Some(Vec::new());
        }
        let levels = ordered(offered);
        if self.listed().is_some() {
            let Some(entry) = self.entry(engine, model) else {
                return Some(Vec::new());
            };
            let ranges: Vec<Vec<String>> = entry["tiers"]
                .as_object()
                .map(|tiers| {
                    tiers
                        .values()
                        .map(|r| Self::range_levels(r, &levels))
                        .collect()
                })
                .unwrap_or_default();
            return Some(
                levels
                    .iter()
                    .filter(|l| ranges.iter().any(|r| r.contains(l)))
                    .cloned()
                    .collect(),
            );
        }
        Some(if self.tiers(engine, model).is_empty() {
            Vec::new()
        } else {
            levels
        })
    }

    /// The Effort row: its levels, the current one and the words under it
    /// (`coordinatorEfforts` and the row's description in orch-defaults.tsx).
    pub fn effort(&self, coordinator: &Value) -> (Vec<String>, String, &'static str) {
        let engine = text(coordinator, "engine").unwrap_or_default();
        let model = text(coordinator, "model").unwrap_or_default();
        let found = self
            .catalogue_model(engine, model)
            .map(|row| strings(row.get("efforts")));
        let offered = found
            .clone()
            .unwrap_or_else(|| GENERAL.iter().map(|l| (*l).to_owned()).collect());
        let allowed = self.allowed(engine, model, &offered);
        let (levels, observed, outside) = match &allowed {
            Some(list) if !list.is_empty() => (ordered(list), found.is_some(), false),
            _ => {
                let (levels, observed) = match &found {
                    Some(own) => (
                        ordered(own).into_iter().filter(|l| l != "max").collect(),
                        true,
                    ),
                    None => (GENERAL.iter().map(|l| (*l).to_owned()).collect(), false),
                };
                (levels, observed, allowed.is_some())
            }
        };
        let listed = self.listed().is_some();
        let note = if outside {
            if listed {
                NOT_IN_LIST
            } else {
                NO_TIER
            }
        } else if !observed {
            FALLBACK_EFFORTS
        } else if self.allowed(engine, model, &[]).is_none() {
            REPORTED_EFFORTS
        } else if listed {
            LIST_EFFORTS
        } else {
            TIER_EFFORTS
        };
        let thought = text(&coordinator["parameters"], "thought_level").unwrap_or_default();
        let current = resolve_effort(
            text(coordinator, "effort").unwrap_or_default(),
            thought,
            &levels,
        );
        (levels, current, note)
    }

    /// The Status row (`coordinatorResolution`): whether new tasks are bound, its words,
    /// and the page that fixes it.
    pub fn status(&self, defaults: &Value) -> (bool, String, &'static str) {
        let fix = if self.listed().is_some() {
            FIX_IN_LIST
        } else {
            FIX_IN_MODELS
        };
        let catalogue = self.config["catalogue"].as_object();
        if let Some(route) = defaults.get("routeDefault").filter(|r| r.is_object()) {
            let model = text(route, "model").unwrap_or_default();
            let engine = catalogue.and_then(|c| {
                c.iter()
                    .find(|(e, _)| self.catalogue_model(e, model).is_some())
                    .map(|(e, _)| e.as_str())
            });
            let words = match engine {
                Some(e) => format!(
                    "Bound to {} · {}, exact route",
                    engine_label(e),
                    self.model_label(e, model)
                ),
                None => format!("Bound to {model}, exact route"),
            };
            return (true, words, "");
        }
        let Some(coordinator) = defaults.get("coordinator").filter(|c| c.is_object()) else {
            return (false, "No coordinator is chosen.".into(), fix);
        };
        let engine = text(coordinator, "engine").unwrap_or_default();
        let model = text(coordinator, "model").unwrap_or_default();
        let deny = self.deny();
        let refusal = if deny.contains(&format!("{engine}/*")) {
            Some(format!("{} is turned off in Models.", engine_label(engine)))
        } else if deny
            .iter()
            .any(|d| d == model || *d == format!("{engine}/{model}"))
        {
            Some("A deny rule refuses this model.".into())
        } else if !self.enabled(engine, model) {
            Some("This model is off in Models.".into())
        } else if self.catalogue_model(engine, model).is_none() {
            Some("The engine does not offer this model now.".into())
        } else if self.listed().is_some() {
            self.entry(engine, model)
                .is_none()
                .then(|| "This model is not in Coordinator models, so it cannot coordinate.".into())
        } else if self.constrained() && self.tiers(engine, model).is_empty() {
            Some("This model has no tier in Models, so it cannot coordinate.".into())
        } else {
            None
        };
        match refusal {
            Some(words) => (false, words, fix),
            None => (
                true,
                format!(
                    "Bound to {} · {}",
                    engine_label(engine),
                    self.model_label(engine, model)
                ),
                "",
            ),
        }
    }
}

/// `More coordinator parameters` (KeyValues): each saved parameter's name and value.
pub fn parameters(coordinator: &Value) -> Vec<(String, String)> {
    coordinator["parameters"]
        .as_object()
        .map(|values| {
            values
                .iter()
                .map(|(name, value)| {
                    let value = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    (name.clone(), value)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ids(levels: &[&str]) -> Vec<String> {
        levels.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn levels_sort_from_the_lowest_and_resolve_to_the_nearest() {
        assert_eq!(
            ordered(&ids(&["max", "low", "default", "high", "low"])),
            ids(&["low", "high", "max"])
        );
        let offered = ids(&["low", "medium", "high"]);
        assert_eq!(resolve_effort("medium", "", &offered), "medium");
        assert_eq!(resolve_effort("", "high", &offered), "high");
        assert_eq!(resolve_effort("", "", &offered), "medium");
        assert_eq!(resolve_effort("xhigh", "", &offered), "high");
        assert_eq!(
            resolve_effort("max", "", &ids(&["low", "medium"])),
            "medium"
        );
    }

    /// The seeded Dev service's read: no engine is set up, so the catalogue is empty and
    /// the saved coordinator is not offered now.
    fn no_engines() -> Value {
        json!({"config": {
            "catalogue": {"claude-agent-acp": {"failed": false, "models": []}},
            "setup": {"claude-agent-acp": {"status": "not_downloaded"}},
            "surfaces": {
                "routing": {
                    "coordinatorModels": [{"engine": "claude-agent-acp", "model": "opus",
                        "tiers": {"flagship": {"min": "low", "max": "xhigh"}}}],
                    "deny": ["opencode/*"],
                    "engines": {"claude-agent-acp": {"enabled": ["opus"], "tiers": {"opus": ["flagship"]}}}
                },
                "user_defaults": {"coordinator": {"engine": "claude-agent-acp", "model": "opus",
                    "effort": "medium", "parameters": {"thought_level": "medium"}}}
            }
        }})
    }

    #[test]
    fn a_coordinator_the_engines_do_not_offer_shows_as_the_webview_shows_it() {
        let read = no_engines();
        let rules = Rules::new(&read);
        let defaults = &read["config"]["surfaces"]["user_defaults"];
        let coordinator = &defaults["coordinator"];
        assert!(!rules.available("claude-agent-acp", "opus"));
        assert_eq!(
            rules.pick_label("claude-agent-acp", "opus"),
            "claude-agent-acp|opus"
        );
        let (levels, current, note) = rules.effort(coordinator);
        assert_eq!(levels, ids(&["low", "medium", "high"]));
        assert_eq!((current.as_str(), note), ("medium", NOT_IN_LIST));
        assert_eq!(
            rules.status(defaults),
            (
                false,
                "The engine does not offer this model now.".into(),
                FIX_IN_LIST
            )
        );
        assert_eq!(
            parameters(coordinator),
            [("thought_level".to_owned(), "medium".to_owned())]
        );
    }

    #[test]
    fn an_offered_coordinator_is_bound_with_the_levels_of_its_ranges() {
        let mut read = no_engines();
        read["config"]["setup"]["claude-agent-acp"]["status"] = "connected".into();
        read["config"]["catalogue"]["claude-agent-acp"]["models"] = json!([{"id": "opus", "label": "Claude Opus", "efforts": ["low", "medium", "high", "xhigh", "max"]}]);
        let rules = Rules::new(&read);
        let defaults = &read["config"]["surfaces"]["user_defaults"];
        assert_eq!(rules.pick_label("claude-agent-acp", "opus"), "Claude Opus");
        let (levels, current, note) = rules.effort(&defaults["coordinator"]);
        assert_eq!(levels, ids(&["low", "medium", "high", "xhigh"]));
        assert_eq!((current.as_str(), note), ("medium", LIST_EFFORTS));
        assert_eq!(
            rules.status(defaults),
            (true, "Bound to Claude · Claude Opus".into(), "")
        );
    }

    #[test]
    fn refusals_and_an_unset_coordinator_say_why() {
        let mut read = no_engines();
        read["config"]["surfaces"]["routing"]["deny"] = json!(["claude-agent-acp/*"]);
        let rules = Rules::new(&read);
        assert_eq!(
            rules.status(&read["config"]["surfaces"]["user_defaults"]).1,
            "Claude is turned off in Models."
        );
        let unset = json!({"coordinator": null});
        assert_eq!(
            rules.status(&unset),
            (false, "No coordinator is chosen.".into(), FIX_IN_LIST)
        );
        let mut open = no_engines();
        open["config"]["surfaces"]["routing"] = json!({});
        let rules = Rules::new(&open);
        let (levels, _, note) =
            rules.effort(&open["config"]["surfaces"]["user_defaults"]["coordinator"]);
        assert_eq!(
            (levels, note),
            (ids(&["low", "medium", "high"]), FALLBACK_EFFORTS)
        );
    }
}

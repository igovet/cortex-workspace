//! Settings bounded context: typed, lossless views over the ORIGINAL user JSON files.
//! Unknown fields are preserved via `#[serde(flatten)] extra`. These are configuration
//! documents (edited by the user / other tools), so their fields are open; semantic
//! checks live in `validate()`.
use crate::kernel::DomainError;
use crate::routing::{Effort, Tier};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}
impl OneOrMany {
    pub fn items(&self) -> Vec<&str> {
        match self {
            OneOrMany::One(s) => vec![s.as_str()],
            OneOrMany::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffortRange {
    pub min: String,
    pub max: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ModelPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_floor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_ladder: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_efforts: Option<IndexMap<String, EffortRange>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_for: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_names: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EngineModels {
    #[serde(default)]
    pub auto: Vec<String>,
    #[serde(default)]
    pub tiers: IndexMap<String, OneOrMany>,
    #[serde(default)]
    pub policy: IndexMap<String, ModelPolicy>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorModel {
    pub engine: String,
    pub model: String,
    #[serde(default)]
    pub tiers: IndexMap<String, EffortRange>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `routing.json`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Routing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_policy_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub enabled: IndexMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub models: IndexMap<String, EngineModels>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coordinator_models: Vec<CoordinatorModel>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Routing {
    /// Semantic checks: effort/tier names parse, `auto` models have tiers and policies reference known models.
    pub fn validate(&self) -> Result<(), DomainError> {
        let mut issues = vec![];
        for (engine, m) in &self.models {
            for model in &m.auto {
                if !m.tiers.contains_key(model) {
                    issues.push(format!("{engine}/{model}: no tiers declared"));
                }
            }
            for (model, t) in &m.tiers {
                for tier in t.items() {
                    if tier.parse::<Tier>().is_err() {
                        issues.push(format!("{engine}/{model}: unknown tier `{tier}`"));
                    }
                }
            }
            for (model, p) in &m.policy {
                for e in p.effort_floor.iter().chain(p.max_effort.iter()).chain(p.effort_ladder.iter().flatten()) {
                    if e.parse::<Effort>().is_err() {
                        issues.push(format!("{engine}/{model}: unknown effort `{e}`"));
                    }
                }
                if let (Some(Ok(f)), Some(Ok(x))) =
                    (p.effort_floor.as_deref().map(str::parse::<Effort>), p.max_effort.as_deref().map(str::parse::<Effort>))
                {
                    if f > x {
                        issues.push(format!("{engine}/{model}: effort_floor above max_effort"));
                    }
                }
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(DomainError::Invalid(issues.join("; ")))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorDefault {
    pub engine: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Map<String, Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl CoordinatorDefault {
    pub fn effort(&self) -> Option<Effort> {
        let p = self.parameters.as_ref()?;
        ["thought_level", "reasoning_effort"].iter().find_map(|k| p.get(*k)?.as_str()?.parse().ok())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DefaultsInner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<CoordinatorDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `defaults.json`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Defaults {
    #[serde(default)]
    pub defaults: DefaultsInner,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl Defaults {
    pub fn coordinator(&self) -> Option<&CoordinatorDefault> {
        self.defaults.coordinator.as_ref()
    }
    pub fn language(&self) -> Option<&str> {
        self.defaults.language.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    #[serde(default)]
    pub id: String,
    pub engine: String,
    #[serde(default)]
    pub launch_command: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `connections.json`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Connections {
    #[serde(default)]
    pub connections: IndexMap<String, Connection>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl Connections {
    pub fn for_engine(&self, engine: &str) -> Option<&Connection> {
        self.connections.values().find(|c| c.engine == engine)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<String>,
    #[serde(default)]
    pub settings: IndexMap<String, Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl Preset {
    pub fn routing(&self) -> Option<Result<Routing, DomainError>> {
        self.settings.get("routing").map(|v| serde_json::from_value(v.clone()).map_err(|e| DomainError::Parse(e.to_string())))
    }
}

/// `routing-profiles.json`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingProfiles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<Value>,
    #[serde(default)]
    pub pending: Option<Value>,
    #[serde(default)]
    pub profiles: IndexMap<String, Preset>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl RoutingProfiles {
    pub fn preset(&self, name: &str) -> Option<&Preset> {
        self.profiles.get(name)
    }

    /// Activate a preset: marks it active and returns the routing (and user defaults, when the preset has
    /// them) that must become the live `routing.json` / `defaults.json`. Unknown presets are rejected.
    pub fn activate(&mut self, name: &str) -> Result<(Routing, Option<Defaults>), DomainError> {
        let preset = self.profiles.get(name).ok_or_else(|| DomainError::Invalid(format!("unknown routing profile `{name}`")))?;
        let routing = preset
            .routing()
            .ok_or_else(|| DomainError::Invalid(format!("profile `{name}` has no routing section")))??;
        routing.validate()?;
        let defaults = match preset.settings.get("user_defaults") {
            Some(v) => Some(serde_json::from_value::<Defaults>(v.clone()).map_err(|e| DomainError::Parse(e.to_string()))?),
            None => None,
        };
        self.active = Some(name.to_string());
        let at = chrono::Utc::now().to_rfc3339();
        self.applied = Some(serde_json::json!({"profile": name, "at": at}));
        Ok((routing, defaults))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rt<T: Serialize + for<'a> Deserialize<'a>>(v: Value) -> Value {
        serde_json::to_value(serde_json::from_value::<T>(v).unwrap()).unwrap()
    }

    #[test]
    fn routing_roundtrip_is_lossless_with_unknown_fields() {
        let v = json!({
            "model_policy_version": 2, "deny": ["opencode/*"],
            "enabled": {"a": ["m"], "b": []},
            "providers": ["a"],
            "models": {"a": {"auto": ["m"], "tiers": {"m": ["standard","light"], "n": "deep"},
               "policy": {"m": {"effort_floor":"low","max_effort":"high","preferred_for":["x"],"future":{"k":1}}}, "zzz": 1}},
            "quota_windows": {"a": [1]},
            "coordinator_models": [{"engine":"a","model":"m","tiers":{"flagship":{"min":"low","max":"high"}},"note":"n"}]
        });
        assert_eq!(rt::<Routing>(v.clone()), v);
        let r: Routing = serde_json::from_value(v).unwrap();
        assert_eq!(r.models["a"].tiers["m"].items(), vec!["standard", "light"]);
        assert_eq!(r.models["a"].tiers["n"].items(), vec!["deep"]);
    }
    #[test]
    fn defaults_and_connections_roundtrip() {
        let d = json!({"ceiling":{"x":null},"defaults":{"coordinator":{"engine":"a","model":"m","parameters":{"thought_level":"medium"}},"language":"ru","parameters":{"thought_level":"medium"}}});
        assert_eq!(rt::<Defaults>(d.clone()), d);
        let dd: Defaults = serde_json::from_value(d).unwrap();
        assert_eq!(dd.coordinator().unwrap().effort(), Some(Effort::Medium));
        assert_eq!(dd.language(), Some("ru"));
        let c = json!({"connections":{"cn_1":{"id":"cn_1","engine":"a","launch_command":["x","y"],"name":"n"}},"schema_version":1,"override_history":{}});
        assert_eq!(rt::<Connections>(c.clone()), c);
        let cc: Connections = serde_json::from_value(c).unwrap();
        assert!(cc.for_engine("a").is_some() && cc.for_engine("b").is_none());
    }
    #[test]
    fn profiles_roundtrip_and_preset_routing() {
        let p = json!({"format":2,"active":"x","applied":{"profile":"x"},"pending":null,
            "profiles":{"x":{"description":"d","sections":["routing"],"settings":{"routing":{"deny":["a/*"]},"user_defaults":{}},"created_at":"t"}}});
        assert_eq!(rt::<RoutingProfiles>(p.clone()), p);
        let pp: RoutingProfiles = serde_json::from_value(p).unwrap();
        assert_eq!(pp.preset("x").unwrap().routing().unwrap().unwrap().deny, vec!["a/*"]);
    }
    #[test]
    fn activate_returns_routing_and_marks_active() {
        let mut p: RoutingProfiles = serde_json::from_value(json!({"active":"a","profiles":{
            "a":{"settings":{"routing":{"deny":["x/*"]}}},
            "b":{"settings":{"routing":{"deny":["y/*"]},"user_defaults":{"defaults":{"language":"en"}}}},
            "c":{"settings":{}}}})).unwrap();
        let (r, d) = p.activate("b").unwrap();
        assert_eq!(r.deny, vec!["y/*"]);
        assert_eq!(d.unwrap().language(), Some("en"));
        assert_eq!(p.active.as_deref(), Some("b"));
        assert_eq!(p.applied.as_ref().unwrap()["profile"], "b");
        assert!(p.activate("zzz").is_err());
        assert!(p.activate("c").is_err());
        assert_eq!(p.active.as_deref(), Some("b"), "failed activation keeps the active profile");
    }

    #[test]
    fn validate_catches_bad_values() {
        let r: Routing = serde_json::from_value(json!({"models":{"a":{"auto":["m"],"tiers":{"m":"huge"},"policy":{"m":{"effort_floor":"max","max_effort":"low"}}}}})).unwrap();
        let e = r.validate().unwrap_err().to_string();
        assert!(e.contains("unknown tier") && e.contains("above max_effort"), "{e}");
        let r: Routing = serde_json::from_value(json!({"models":{"a":{"auto":["m"]}}})).unwrap();
        assert!(r.validate().is_err());
        Routing::default().validate().unwrap();
    }
}

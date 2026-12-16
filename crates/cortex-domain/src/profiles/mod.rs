use crate::kernel::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One entry of `resources/agents/profiles.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerProfile {
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub select_when: String,
    #[serde(default)]
    pub avoid_when: String,
    #[serde(default)]
    pub report_template: String,
    /// `read_only` | `write` ...
    #[serde(default)]
    pub access_class: String,
    #[serde(default)]
    pub base: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl WorkerProfile {
    pub fn is_read_only(&self) -> bool {
        self.access_class == "read_only"
    }
}

pub fn parse_profiles(json: &str) -> Result<Vec<WorkerProfile>, DomainError> {
    #[derive(Deserialize)]
    struct File {
        profiles: Vec<WorkerProfile>,
    }
    serde_json::from_str::<File>(json).map(|f| f.profiles).map_err(|e| DomainError::Parse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_real_profiles_file() {
        let s = include_str!("../../../../resources/agents/profiles.json");
        let p = parse_profiles(s).unwrap();
        let names: Vec<_> = p.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["build_verification", "code_reviewer", "explorer", "general", "senior_consultant"]);
        assert!(p.iter().find(|p| p.name == "explorer").unwrap().is_read_only());
        assert!(!p.iter().find(|p| p.name == "general").unwrap().is_read_only());
        assert!(!p[0].base.is_empty());
    }
}

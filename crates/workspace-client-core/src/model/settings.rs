use super::{AccessMode, Language, MachineId, ReadState};
use serde::{Deserialize, Serialize};

/// Settings file revisions are not Core counters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SettingsRevision(pub String);

/// The files use different saved schemas; the file key and revision bind its payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSettings {
    pub machine_id: MachineId,
    pub file: String,
    pub revision: SettingsRevision,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<AccessMode>,
    pub language: Option<Language>,
}

pub type CatalogueState = ReadState<Vec<CatalogueModel>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogueModel {
    pub id: String,
    pub route_id: Option<String>,
    pub label: String,
    pub efforts: Vec<String>,
    pub observed: bool,
    pub context_window: Option<u64>,
}

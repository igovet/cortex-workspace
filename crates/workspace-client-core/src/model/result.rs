use serde::{Deserialize, Serialize};

pub use workspace_protocol::core::MutationReceipt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    NotRun,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub name: String,
    pub kind: Option<CheckKind>,
    pub outcome: CheckOutcome,
    pub detail: String,
    pub blocking: Option<bool>,
    pub receipt: Option<CommandReceipt>,
    pub running: Option<bool>,
    pub technical_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandReceipt {
    pub tool_call_ref: String,
    pub argv: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultRecord {
    pub version: u64,
    pub kind: Option<ResultKind>,
    pub source_version: Option<String>,
    pub warnings: Option<Vec<String>>,
    pub at: Option<i64>,
    pub digest: String,
    pub summary: String,
    pub checks: Vec<Check>,
    pub acceptance_available: Option<bool>,
    pub automatic_ready: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    Automated,
    Manual,
    Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultKind {
    Answer,
    Work,
    Unknown,
}

/// Deferred reads may name a result without binding it to a digest.
/// These facts must never be treated as an acceptable result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingResult {
    pub version: Option<u64>,
    pub source_version: Option<String>,
    pub summary: Option<String>,
    pub kind: Option<ResultKind>,
    pub checks: Option<Vec<Check>>,
    pub acceptance_available: Option<bool>,
}

/// Product saves have both legacy numeric and exact string revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AcceptanceVersion {
    Exact(String),
    Legacy(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Acceptance {
    pub version: AcceptanceVersion,
    pub digest: String,
    pub display_version: Option<u64>,
    pub at: Option<i64>,
    pub automatic: Option<bool>,
    pub open: Option<OpenCheckCounts>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCheckCounts {
    pub failed: u64,
    pub not_run: u64,
    pub unverified: u64,
}

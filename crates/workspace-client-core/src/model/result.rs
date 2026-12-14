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
    /// Who recorded the outcome: `runtime` or `worker`.
    #[serde(default)]
    pub source: Option<String>,
    /// The check's command and its retained output, when the result carries them.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub output: Option<String>,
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
    /// The task's outcome criteria as the result scope reports them.
    #[serde(default)]
    pub criteria: Option<Vec<ResultCriterion>>,
    /// What the result left unverified, with why (`Remaining checks and limitations`).
    #[serde(default)]
    pub open_checks: Option<Vec<ResultOpenCheck>>,
    /// Some historical criteria could not be included.
    #[serde(default)]
    pub criteria_partial: Option<bool>,
}

/// One outcome criterion of a result: `status` is `reported_done`, `open` or
/// `owner_closed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultCriterion {
    pub id: String,
    pub statement: String,
    pub status: String,
    #[serde(default)]
    pub evidence: Option<String>,
}

/// One remaining check or limitation the result discloses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultOpenCheck {
    pub name: String,
    #[serde(default)]
    pub detail: Option<String>,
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

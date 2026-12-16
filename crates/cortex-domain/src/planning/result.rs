use crate::kernel::DomainError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    Approve,
    RequestChanges,
    Block,
    Incomplete,
}

impl<'de> Deserialize<'de> for Verdict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.to_ascii_uppercase().as_str() {
            "APPROVE" => Ok(Verdict::Approve),
            "REQUEST_CHANGES" => Ok(Verdict::RequestChanges),
            "BLOCK" => Ok(Verdict::Block),
            "INCOMPLETE" => Ok(Verdict::Incomplete),
            _ => Err(serde::de::Error::custom(format!("unknown verdict `{s}`"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    NotRun,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    name: String,
    outcome: CheckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocker: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}
impl Check {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn outcome(&self) -> CheckOutcome {
        self.outcome
    }
    pub fn command(&self) -> Option<&[String]> {
        self.command.as_deref()
    }
    pub fn blocker(&self) -> Option<&str> {
        self.blocker.as_deref()
    }
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }
}

#[derive(Deserialize)]
struct RawResult {
    summary: String,
    report: String,
    #[serde(default)]
    checks: Vec<Check>,
    objective_status: Option<String>,
    verdict: Option<Verdict>,
    #[serde(default)]
    findings: Vec<Value>,
    #[serde(default)]
    remaining: Vec<String>,
    report_title: Option<String>,
    request_key: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Parsed `result_submit` arguments (execution and review variants). Summary and report are non-empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawResult")]
pub struct WorkerResult {
    summary: String,
    report: String,
    checks: Vec<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    objective_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<Verdict>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    findings: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    remaining: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_key: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl TryFrom<RawResult> for WorkerResult {
    type Error = DomainError;
    fn try_from(r: RawResult) -> Result<Self, DomainError> {
        if r.summary.trim().is_empty() || r.report.trim().is_empty() {
            return Err(DomainError::Invalid("result summary and report must not be empty".into()));
        }
        Ok(Self {
            summary: r.summary,
            report: r.report,
            checks: r.checks,
            objective_status: r.objective_status,
            verdict: r.verdict,
            findings: r.findings,
            remaining: r.remaining,
            report_title: r.report_title,
            request_key: r.request_key,
            extra: r.extra,
        })
    }
}

impl WorkerResult {
    pub fn from_value(v: &Value) -> Result<Self, DomainError> {
        serde_json::from_value(v.clone()).map_err(|e| DomainError::Parse(e.to_string()))
    }
    pub fn summary(&self) -> &str {
        &self.summary
    }
    pub fn report(&self) -> &str {
        &self.report
    }
    pub fn checks(&self) -> &[Check] {
        &self.checks
    }
    pub fn verdict(&self) -> Option<Verdict> {
        self.verdict
    }
    pub fn findings(&self) -> &[Value] {
        &self.findings
    }
    pub fn remaining(&self) -> &[String] {
        &self.remaining
    }
    pub fn report_title(&self) -> Option<&str> {
        self.report_title.as_deref()
    }
    pub fn request_key(&self) -> Option<&str> {
        self.request_key.as_deref()
    }
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }
    pub fn is_review(&self) -> bool {
        self.verdict.is_some()
    }
    pub fn is_complete(&self) -> bool {
        self.objective_status.as_deref() != Some("partial")
    }
    pub fn failed_checks(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| c.outcome == CheckOutcome::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynthesisOutcome {
    pub id: String,
    /// done | not_done
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotVerified {
    pub item: String,
    pub blocker: String,
}

#[derive(Deserialize)]
struct RawSynthesis {
    text: String,
    #[serde(default)]
    outcomes: Vec<SynthesisOutcome>,
    #[serde(default)]
    not_verified: Vec<NotVerified>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Parsed `synthesis_submit` arguments; text is non-empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawSynthesis")]
pub struct Synthesis {
    text: String,
    outcomes: Vec<SynthesisOutcome>,
    not_verified: Vec<NotVerified>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl TryFrom<RawSynthesis> for Synthesis {
    type Error = DomainError;
    fn try_from(r: RawSynthesis) -> Result<Self, DomainError> {
        if r.text.trim().is_empty() {
            return Err(DomainError::Invalid("synthesis text must not be empty".into()));
        }
        Ok(Self { text: r.text, outcomes: r.outcomes, not_verified: r.not_verified, extra: r.extra })
    }
}

impl Synthesis {
    pub fn from_value(v: &Value) -> Result<Self, DomainError> {
        serde_json::from_value(v.clone()).map_err(|e| DomainError::Parse(e.to_string()))
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn outcomes(&self) -> &[SynthesisOutcome] {
        &self.outcomes
    }
    pub fn not_verified(&self) -> &[NotVerified] {
        &self.not_verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn execution_result() {
        let r = WorkerResult::from_value(&json!({
            "report":"# r","summary":"s","request_key":"k1","objective_status":"complete",
            "checks":[{"name":"build","outcome":"passed","command":["cargo","build"],"tool_call_ref":"x"}],
            "future_field": 1
        })).unwrap();
        assert!(!r.is_review() && r.is_complete());
        assert_eq!(r.checks()[0].extra()["tool_call_ref"], "x");
        assert_eq!(r.extra()["future_field"], 1);
        assert_eq!(r.checks()[0].outcome(), CheckOutcome::Passed);
    }
    #[test]
    fn review_result_verdicts_case_insensitive() {
        for (s, v) in [("APPROVE", Verdict::Approve), ("request_changes", Verdict::RequestChanges), ("BLOCK", Verdict::Block), ("incomplete", Verdict::Incomplete)] {
            let r = WorkerResult::from_value(&json!({"report":"r","summary":"s","checks":[],"request_key":"k","verdict":s,"findings":[{"type":"repair","fix":"x"}]})).unwrap();
            assert_eq!(r.verdict(), Some(v));
            assert!(r.is_review());
            assert_eq!(r.findings().len(), 1);
        }
        assert!(WorkerResult::from_value(&json!({"report":"r","summary":"s","verdict":"MAYBE"})).is_err());
        let r = WorkerResult::from_value(&json!({"report":"r","summary":"s","verdict":"approve"})).unwrap();
        assert_eq!(serde_json::to_value(&r).unwrap()["verdict"], "APPROVE");
    }
    #[test]
    fn partial_and_failed_checks() {
        let r = WorkerResult::from_value(&json!({"report":"r","summary":"s","objective_status":"partial","checks":[{"name":"t","outcome":"failed"}]})).unwrap();
        assert!(!r.is_complete());
        assert_eq!(r.failed_checks().count(), 1);
    }
    #[test]
    fn invariants() {
        assert!(WorkerResult::from_value(&json!({"summary":"s"})).is_err());
        assert!(WorkerResult::from_value(&json!({"summary":" ","report":"r"})).is_err());
        assert!(WorkerResult::from_value(&json!({"summary":"s","report":"r","checks":[{"name":"x","outcome":"weird"}]})).is_err());
        assert!(Synthesis::from_value(&json!({"text":""})).is_err());
    }
    #[test]
    fn synthesis() {
        let s = Synthesis::from_value(&json!({"text":"done","outcomes":[{"id":"o1","status":"done","evidence":"e"}],"not_verified":[{"item":"lint","blocker":"no tool"}]})).unwrap();
        assert_eq!(s.outcomes()[0].status, "done");
        assert_eq!(s.not_verified()[0].item, "lint");
    }
}

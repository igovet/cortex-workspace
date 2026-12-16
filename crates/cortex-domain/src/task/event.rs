use super::aggregate::TaskState;
use crate::kernel::{NodeId, QuestionId, ReportId, TaskId};
use crate::routing::Route;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Append-only task events (`events.jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    TaskCreated { task_id: TaskId, at: DateTime<Utc> },
    StateChanged { task_id: TaskId, from: TaskState, to: TaskState, at: DateTime<Utc> },
    PlanAccepted { task_id: TaskId, nodes: u32, at: DateTime<Utc> },
    NodeStarted { node_id: NodeId, route: Route, attempt: u32, at: DateTime<Utc> },
    NodeCompleted { node_id: NodeId, summary: String, at: DateTime<Utc> },
    NodeFailed { node_id: NodeId, error: String, at: DateTime<Utc> },
    VerificationRecorded { task_id: TaskId, passed: bool, failed: u32, run: u32, at: DateTime<Utc> },
    QuestionAsked { question_id: QuestionId, at: DateTime<Utc> },
    QuestionAnswered { question_id: QuestionId, at: DateTime<Utc> },
    ReportPublished { report_id: ReportId, node_id: Option<NodeId>, at: DateTime<Utc> },
    OwnerMessage { text: String, at: DateTime<Utc> },
    Note { text: String, at: DateTime<Utc> },
}

impl DomainEvent {
    pub fn at(&self) -> DateTime<Utc> {
        use DomainEvent::*;
        match self {
            TaskCreated { at, .. } | StateChanged { at, .. } | PlanAccepted { at, .. }
            | NodeStarted { at, .. } | NodeCompleted { at, .. } | NodeFailed { at, .. }
            | QuestionAsked { at, .. } | QuestionAnswered { at, .. } | ReportPublished { at, .. }
            | VerificationRecorded { at, .. } | OwnerMessage { at, .. } | Note { at, .. } => *at,
        }
    }
    pub fn note(text: impl Into<String>) -> Self {
        DomainEvent::Note { text: text.into(), at: Utc::now() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tagged_roundtrip() {
        let e = DomainEvent::StateChanged {
            task_id: TaskId::parse("t_1").unwrap(),
            from: TaskState::Draft,
            to: TaskState::Planning,
            at: Utc::now(),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains("\"type\":\"state_changed\"") && s.contains("\"to\":\"planning\""));
        assert_eq!(serde_json::from_str::<DomainEvent>(&s).unwrap(), e);
    }
}

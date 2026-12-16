//! Query DTOs for the UI (serializable, no behaviour).
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ChatMessage {
    /// `owner` | `coordinator`
    pub role: String,
    pub text: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WorkerView {
    pub node_id: String,
    pub plan_id: String,
    /// `execution` | `review` | `repair`
    pub kind: String,
    pub role: String,
    pub objective: String,
    /// `pending` | `running` | `completed` | `failed`
    pub status: String,
    pub route: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub dependencies: Vec<String>,
    pub verdict: Option<String>,
    /// Tail of the worker's latest assistant text.
    pub activity: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct QuestionView {
    pub id: String,
    /// `coordinator` or the asking node id.
    pub from: String,
    pub text: String,
    pub options: Vec<String>,
    pub recommended: Option<String>,
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CheckView {
    pub name: String,
    pub outcome: String,
    pub command: Option<Vec<String>>,
    pub blocker: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OutcomeView {
    pub id: String,
    pub status: String,
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SynthesisView {
    pub text: String,
    pub outcomes: Vec<OutcomeView>,
    pub not_verified: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TaskView {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub goal: String,
    pub state: String,
    pub revision: u32,
    pub failure: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub workers: Vec<WorkerView>,
    /// The accepted plan as submitted by the coordinator.
    pub plan: Option<Value>,
    /// First unanswered question.
    pub pending_question: Option<QuestionView>,
    pub questions: Vec<QuestionView>,
    pub answer: Option<String>,
    pub synthesis: Option<SynthesisView>,
    pub verification: Vec<CheckView>,
}

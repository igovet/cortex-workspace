use thiserror::Error;
pub type CoreResult<T> = Result<T, CoreError>;

/// Redacted initiating evidence, not a decision about prompt effects or retry.
#[derive(Clone, Copy, Debug)]
pub enum PromptFailure {
    McpTransportClosed(&'static str),
    Deadline,
    Protocol,
    Interrupted,
    Rpc,
    ProviderLimit,
    Io,
    Other,
}

impl PromptFailure {
    pub fn code(self) -> &'static str {
        match self {
            Self::McpTransportClosed(_) => "cortex_mcp_transport_closed",
            Self::Deadline => "deadline",
            Self::Protocol => "protocol",
            Self::Interrupted => "interrupted",
            Self::Rpc => "rpc",
            Self::ProviderLimit => "provider_limit",
            Self::Io => "io",
            Self::Other => "other",
        }
    }
}

/// Public codes are value-free. Underlying SQL/IO details stay inside the owner.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("{0}")]
    Refused(&'static str),
    #[error("completion_project_revision_changed")]
    CompletionRevisionDrift(serde_json::Value),
    #[error("{code}")]
    CompletionGap {
        code: &'static str,
        detail: serde_json::Value,
    },
    #[error("{code}")]
    SynthesisCheckNames {
        code: &'static str,
        missing: Vec<String>,
        unknown: Vec<String>,
    },
    #[error("question_state")]
    QuestionState { current: crate::TaskState },
    #[error("{code}")]
    VerificationEntries {
        code: &'static str,
        entries: Vec<(usize, &'static str)>,
    },
    #[error("verification_outcome_binding_changed")]
    VerificationOutcomeBindingChanged {
        command_index: usize,
        submitted: serde_json::Value,
        inherited: serde_json::Value,
    },
    #[error("invalid_required_reports")]
    IndirectRequiredReport { node: usize, entry: usize },
    #[error("invalid_plan_context")]
    PlanContextLimit {
        node: usize,
        field: String,
        limit: usize,
        actual: usize,
    },
    #[error("plan_outcome_limit")]
    PlanOutcomeLimit {
        existing: usize,
        proposed: usize,
        maximum: usize,
    },
    #[error("worker_retry_limit")]
    WorkerRetryLimit(serde_json::Value),
    #[error("technical_recovery_question_actions")]
    RecoveryQuestionActions {
        problem: &'static str,
        expected: Vec<String>,
        received: Vec<String>,
    },
    #[error("native_turn_outcome_unknown")]
    PromptOutcomeUnknown(PromptFailure),
    #[error("external_stop_pending")]
    ExternalStopPending {
        role: String,
        reference: Option<String>,
    },
    #[error("missing_parent_outside_assignment_scope")]
    MissingParentOutsideAssignmentScope { depth: usize },
    #[error("owner_file_lease_held")]
    OwnerFileLeaseHeld {
        path: crate::store::owner_file_leases::RelativePath,
    },
    #[error("task_file_lease_held")]
    TaskFileLeaseHeld { task: String },
    #[error("unsupported_storage")]
    UnsupportedStorageFormat10,
    #[error("storage_unavailable")]
    Sql(#[from] rusqlite::Error),
    #[error("storage_unavailable")]
    Io(#[from] std::io::Error),
    #[error("invalid_json")]
    Json(#[from] serde_json::Error),
}
impl CoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(code) => code,
            Self::CompletionGap { code, .. } => code,
            Self::VerificationEntries { code, .. } => code,
            Self::VerificationOutcomeBindingChanged { .. } => {
                "verification_outcome_binding_changed"
            }
            Self::CompletionRevisionDrift(_) => "completion_project_revision_changed",
            Self::QuestionState { .. } => "question_state",
            Self::IndirectRequiredReport { .. } => "invalid_required_reports",
            Self::PlanContextLimit { .. } => "invalid_plan_context",
            Self::PlanOutcomeLimit { .. } => "plan_outcome_limit",
            Self::WorkerRetryLimit(_) => "worker_retry_limit",
            Self::RecoveryQuestionActions { .. } => "technical_recovery_question_actions",
            Self::SynthesisCheckNames { code, .. } => code,
            Self::PromptOutcomeUnknown(_) => "native_turn_outcome_unknown",
            Self::ExternalStopPending { .. } => "external_stop_pending",
            Self::MissingParentOutsideAssignmentScope { .. } => {
                "missing_parent_outside_assignment_scope"
            }
            Self::OwnerFileLeaseHeld { .. } => "owner_file_lease_held",
            Self::TaskFileLeaseHeld { .. } => "task_file_lease_held",
            Self::UnsupportedStorageFormat10 => "unsupported_storage",
            Self::Sql(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                "busy"
            }
            Self::Sql(_) | Self::Io(_) => "storage_unavailable",
            Self::Json(_) => "invalid_json",
        }
    }
}
pub(crate) fn refuse<T>(code: &'static str) -> CoreResult<T> {
    Err(CoreError::Refused(code))
}

use crate::kernel::{DomainError, NodeId, ReportId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::event::DomainEvent;

/// Metadata of a published report (the markdown body lives in the store).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportMeta {
    id: ReportId,
    #[serde(default)]
    node: Option<NodeId>,
    title: String,
    #[serde(default)]
    summary: String,
    created_at: DateTime<Utc>,
}

impl ReportMeta {
    pub fn publish(
        node: Option<NodeId>,
        title: impl Into<String>,
        summary: impl Into<String>,
    ) -> Result<(Self, DomainEvent), DomainError> {
        let title = title.into();
        if title.trim().is_empty() {
            return Err(DomainError::Invalid("report title must not be empty".into()));
        }
        let m = Self { id: ReportId::generate(), node, title, summary: summary.into(), created_at: Utc::now() };
        let ev = DomainEvent::ReportPublished { report_id: m.id.clone(), node_id: m.node.clone(), at: m.created_at };
        Ok((m, ev))
    }
    pub fn id(&self) -> &ReportId {
        &self.id
    }
    pub fn node(&self) -> Option<&NodeId> {
        self.node.as_ref()
    }
    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn summary(&self) -> &str {
        &self.summary
    }
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publish_invariants() {
        assert!(ReportMeta::publish(None, " ", "s").is_err());
        let (m, ev) = ReportMeta::publish(None, "T", "s").unwrap();
        assert!(matches!(ev, DomainEvent::ReportPublished { ref report_id, .. } if report_id == m.id()));
    }
}

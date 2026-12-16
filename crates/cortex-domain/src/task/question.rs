use crate::kernel::{DomainError, NodeId, QuestionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::event::DomainEvent;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionSource {
    Coordinator,
    Node(NodeId),
}

/// Owner-facing question. Text is non-empty; it can be answered exactly once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    id: QuestionId,
    from: QuestionSource,
    text: String,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    recommended: Option<String>,
    #[serde(default)]
    answer: Option<String>,
    created_at: DateTime<Utc>,
    #[serde(default)]
    answered_at: Option<DateTime<Utc>>,
}

impl Question {
    pub fn ask(
        from: QuestionSource,
        text: impl Into<String>,
        options: Vec<String>,
        recommended: Option<String>,
    ) -> Result<(Self, DomainEvent), DomainError> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(DomainError::Invalid("question text must not be empty".into()));
        }
        if let Some(r) = &recommended {
            if !options.is_empty() && !options.contains(r) {
                return Err(DomainError::Invalid("recommended answer must be one of the options".into()));
            }
        }
        let now = Utc::now();
        let q = Self {
            id: QuestionId::generate(),
            from,
            text,
            options,
            recommended,
            answer: None,
            created_at: now,
            answered_at: None,
        };
        let ev = DomainEvent::QuestionAsked { question_id: q.id.clone(), at: now };
        Ok((q, ev))
    }
    pub fn id(&self) -> &QuestionId {
        &self.id
    }
    pub fn from(&self) -> &QuestionSource {
        &self.from
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn options(&self) -> &[String] {
        &self.options
    }
    pub fn recommended(&self) -> Option<&str> {
        self.recommended.as_deref()
    }
    pub fn answer_text(&self) -> Option<&str> {
        self.answer.as_deref()
    }
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
    pub fn is_pending(&self) -> bool {
        self.answer.is_none()
    }
    pub fn answer(&mut self, text: impl Into<String>) -> Result<DomainEvent, DomainError> {
        let text = text.into();
        if !self.is_pending() {
            return Err(DomainError::Invalid("question already answered".into()));
        }
        if text.trim().is_empty() {
            return Err(DomainError::Invalid("answer must not be empty".into()));
        }
        let now = Utc::now();
        self.answer = Some(text);
        self.answered_at = Some(now);
        Ok(DomainEvent::QuestionAnswered { question_id: self.id.clone(), at: now })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn answer_flow_and_serde() {
        let (mut q, ev) = Question::ask(QuestionSource::Node(NodeId::parse("n_a").unwrap()), "Which db?", vec!["pg".into()], None).unwrap();
        assert!(matches!(ev, DomainEvent::QuestionAsked { .. }));
        assert!(q.is_pending());
        assert!(q.answer("  ").is_err());
        assert!(matches!(q.answer("pg").unwrap(), DomainEvent::QuestionAnswered { .. }));
        assert!(!q.is_pending());
        assert!(q.answer("again").is_err(), "answered once");
        let back: Question = serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
        assert_eq!(back, q);
        assert_eq!(serde_json::to_value(QuestionSource::Coordinator).unwrap(), "coordinator");
    }
    #[test]
    fn invariants() {
        assert!(Question::ask(QuestionSource::Coordinator, "", vec![], None).is_err());
        assert!(Question::ask(QuestionSource::Coordinator, "q", vec!["a".into()], Some("b".into())).is_err());
        assert!(Question::ask(QuestionSource::Coordinator, "q", vec!["a".into()], Some("a".into())).is_ok());
    }
}

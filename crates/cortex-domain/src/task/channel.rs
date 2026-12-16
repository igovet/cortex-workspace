use crate::kernel::{ChannelId, DomainError, NodeId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRole {
    Coordinator,
    Worker,
}

/// MCP channel identity. The secret itself is never stored, only its sha256 hex (set by the adapter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    id: ChannelId,
    role: ChannelRole,
    /// e.g. `worker-general`
    #[serde(default)]
    profile: String,
    /// `execution` | `review` | empty for coordinator
    #[serde(default)]
    stage: String,
    #[serde(default)]
    node: Option<NodeId>,
    #[serde(default)]
    secret_sha256: String,
    #[serde(default)]
    revoked: bool,
    created_at: DateTime<Utc>,
}

impl Channel {
    pub fn coordinator() -> Self {
        Self::build(ChannelRole::Coordinator, "", "", None)
    }
    /// Workers must name their profile, stage and node.
    pub fn worker(profile: &str, stage: &str, node: NodeId) -> Result<Self, DomainError> {
        if profile.is_empty() || !matches!(stage, "execution" | "review") {
            return Err(DomainError::Invalid("worker channel needs a profile and stage execution|review".into()));
        }
        Ok(Self::build(ChannelRole::Worker, profile, stage, Some(node)))
    }
    fn build(role: ChannelRole, profile: &str, stage: &str, node: Option<NodeId>) -> Self {
        Self {
            id: ChannelId::generate(),
            role,
            profile: profile.into(),
            stage: stage.into(),
            node,
            secret_sha256: String::new(),
            revoked: false,
            created_at: Utc::now(),
        }
    }
    pub fn id(&self) -> &ChannelId {
        &self.id
    }
    pub fn role(&self) -> ChannelRole {
        self.role
    }
    pub fn profile(&self) -> &str {
        &self.profile
    }
    pub fn stage(&self) -> &str {
        &self.stage
    }
    pub fn node(&self) -> Option<&NodeId> {
        self.node.as_ref()
    }
    pub fn secret_sha256(&self) -> &str {
        &self.secret_sha256
    }
    pub fn is_revoked(&self) -> bool {
        self.revoked
    }
    pub fn revoke(&mut self) {
        self.revoked = true;
    }
    /// Called by the repository adapter, which owns hashing.
    pub fn with_secret_hash(mut self, hash: impl Into<String>) -> Self {
        self.secret_sha256 = hash.into();
        self
    }
    /// Catalogue key used by the MCP server: `role|profile|stage` (coordinator => `coordinator||`).
    pub fn catalogue_key(&self) -> String {
        match self.role {
            ChannelRole::Coordinator => "coordinator||".to_string(),
            ChannelRole::Worker => format!("worker|{}|{}", self.profile, self.stage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_and_invariants() {
        assert_eq!(Channel::coordinator().catalogue_key(), "coordinator||");
        let n = NodeId::parse("n_a").unwrap();
        let mut c = Channel::worker("worker-general", "execution", n.clone()).unwrap();
        assert_eq!(c.catalogue_key(), "worker|worker-general|execution");
        assert!(Channel::worker("", "execution", n.clone()).is_err());
        assert!(Channel::worker("w", "oops", n).is_err());
        assert!(!c.is_revoked());
        c.revoke();
        assert!(c.is_revoked());
    }
}

//! Project bounded context.
use crate::kernel::{DomainError, ProjectId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A registered project: a named root directory. Name non-empty, root non-empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    id: ProjectId,
    name: String,
    root: PathBuf,
    created_at: DateTime<Utc>,
}

impl Project {
    pub fn create(name: impl Into<String>, root: impl Into<PathBuf>) -> Result<Self, DomainError> {
        let (name, root) = (name.into(), root.into());
        if name.trim().is_empty() {
            return Err(DomainError::Invalid("project name must not be empty".into()));
        }
        if root.as_os_str().is_empty() {
            return Err(DomainError::Invalid("project root must not be empty".into()));
        }
        Ok(Self { id: ProjectId::generate(), name: name.trim().to_string(), root, created_at: Utc::now() })
    }
    pub fn id(&self) -> &ProjectId {
        &self.id
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invariants() {
        assert!(Project::create("  ", "/x").is_err());
        assert!(Project::create("n", "").is_err());
        let p = Project::create(" My App ", "/x").unwrap();
        assert_eq!(p.name(), "My App");
        let back: Project = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }
}

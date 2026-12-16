use crate::fsutil::sha256_hex;
use cortex_domain::{ProjectId, TaskRef};
use std::path::{Path, PathBuf};

/// The data home (`CORTEX_HOME`, default `~/.cortex-workspace`) and its layout.
#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn from_env() -> Self {
        if let Some(p) = std::env::var_os("CORTEX_HOME").filter(|p| !p.is_empty()) {
            return Self::new(p);
        }
        let base = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Self::new(base.join(".cortex-workspace"))
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }
    pub fn resources_dir(&self) -> PathBuf {
        self.root.join("resources")
    }
    pub fn projects_dir(&self) -> PathBuf {
        self.root.join("projects")
    }
    /// Directory suffix that identifies a project: first 8 hex chars of sha256(project id).
    pub fn project_hash(id: &ProjectId) -> String {
        sha256_hex(id.as_str())[..8].to_string()
    }
    /// Existing directory of a project (`<slug>-<hash8>`), if any.
    pub fn find_project_dir(&self, id: &ProjectId) -> Option<PathBuf> {
        let suffix = format!("-{}", Self::project_hash(id));
        std::fs::read_dir(self.projects_dir())
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&suffix)))
    }
    pub fn task_dir_in(project_dir: &Path, task: &cortex_domain::TaskId) -> PathBuf {
        project_dir.join("tasks").join(task.as_str())
    }
    pub fn find_task_dir(&self, at: &TaskRef) -> Option<PathBuf> {
        self.find_project_dir(&at.project).map(|p| Self::task_dir_in(&p, &at.task))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout() {
        let h = Home::new("/x");
        assert_eq!(h.config_dir(), PathBuf::from("/x/config"));
        assert_eq!(h.projects_dir(), PathBuf::from("/x/projects"));
        let id = ProjectId::parse("p_1").unwrap();
        assert_eq!(Home::project_hash(&id).len(), 8);
        assert!(h.find_project_dir(&id).is_none());
    }
}

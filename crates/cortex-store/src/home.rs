use crate::fsutil::sha256_hex;
use cortex_domain::{ProjectId, TaskRef};
use std::path::{Path, PathBuf};

/// Default data home: `CORTEX_HOME`, else `$XDG_CONFIG_HOME/cortex-workspace`,
/// else `~/.config/cortex-workspace`. Empty variables count as unset.
pub fn default_root(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(p) = var("CORTEX_HOME") {
        return p;
    }
    let config = var("XDG_CONFIG_HOME")
        .unwrap_or_else(|| var("HOME").unwrap_or_else(|| PathBuf::from(".")).join(".config"));
    config.join("cortex-workspace")
}

/// The data home (see [`default_root`]) and its layout.
#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn from_env() -> Self {
        Self::new(default_root(|k| std::env::var_os(k)))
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

    #[test]
    fn default_root_prefers_cortex_home_then_xdg_config_then_home_config() {
        use std::ffi::OsString;
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        assert_eq!(default_root(env(&[("CORTEX_HOME", "/x"), ("HOME", "/h")])), PathBuf::from("/x"));
        assert_eq!(default_root(env(&[("XDG_CONFIG_HOME", "/c"), ("HOME", "/h")])), PathBuf::from("/c/cortex-workspace"));
        assert_eq!(default_root(env(&[("HOME", "/h")])), PathBuf::from("/h/.config/cortex-workspace"));
        assert_eq!(default_root(env(&[("CORTEX_HOME", ""), ("XDG_CONFIG_HOME", ""), ("HOME", "/h")])), PathBuf::from("/h/.config/cortex-workspace"));
    }
}

//! Bundled resources loader (agents, skills, report templates, tools.json) with user overrides.
use crate::home::Home;
use cortex_domain::{parse_profiles, WorkerProfile};
use std::io;
use std::path::{Path, PathBuf};

/// Where packaged installs keep the bundled resources.
pub const SYSTEM_RESOURCES_DIR: &str = "/usr/lib/cortex-workspace-next/resources";

#[derive(Debug, Clone)]
pub struct Resources {
    /// Search order; the first directory that contains the file wins.
    dirs: Vec<PathBuf>,
}

fn safe_component(s: &str) -> io::Result<&str> {
    if s.is_empty() || s.contains(['/', '\\']) || s.contains("..") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unsafe resource name `{s}`")));
    }
    Ok(s)
}

impl Resources {
    pub fn from_dirs(dirs: Vec<PathBuf>) -> Self {
        Self { dirs }
    }
    /// `CORTEX_RESOURCES` (single dir), else `<home>/resources`, `/usr/lib/cortex-workspace-next/resources`, repo `resources`.
    pub fn locate_in(home: &Home) -> Self {
        if let Some(p) = std::env::var_os("CORTEX_RESOURCES").filter(|p| !p.is_empty()) {
            return Self { dirs: vec![PathBuf::from(p)] };
        }
        Self { dirs: Self::default_dirs(home) }
    }
    /// `<home>/resources`, the system install dir, then the repo `resources` dir.
    pub fn default_dirs(home: &Home) -> Vec<PathBuf> {
        vec![
            home.resources_dir(),
            PathBuf::from(SYSTEM_RESOURCES_DIR),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources"),
        ]
    }
    pub fn locate() -> Self {
        Self::locate_in(&Home::from_env())
    }
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    pub fn read(&self, rel: impl AsRef<Path>) -> io::Result<String> {
        let rel = rel.as_ref();
        for d in &self.dirs {
            let p = d.join(rel);
            if p.is_file() {
                return std::fs::read_to_string(p);
            }
        }
        Err(io::Error::new(io::ErrorKind::NotFound, format!("resource not found: {}", rel.display())))
    }
    pub fn profiles(&self) -> io::Result<Vec<WorkerProfile>> {
        parse_profiles(&self.read("agents/profiles.json")?).map_err(io::Error::other)
    }
    /// Agent instruction source of a profile (`profile.source`).
    pub fn agent_source(&self, profile: &WorkerProfile) -> io::Result<String> {
        self.read(Path::new("agents").join(safe_component(&profile.source)?))
    }
    pub fn base(&self, name: &str) -> io::Result<String> {
        self.read(format!("agents/base/{}.md", safe_component(name)?))
    }
    pub fn competency(&self, id: &str) -> io::Result<String> {
        self.read(format!("agents/competencies/{}.md", safe_component(id)?))
    }
    /// `agents/verification-<name>.md` (e.g. `read-only`, `write`, `consultant`).
    pub fn verification(&self, name: &str) -> io::Result<String> {
        self.read(format!("agents/verification-{}.md", safe_component(name)?))
    }
    /// `agents/<name>-protocol.md` (e.g. `worker`, `consultant`).
    pub fn protocol(&self, name: &str) -> io::Result<String> {
        self.read(format!("agents/{}-protocol.md", safe_component(name)?))
    }
    pub fn report_template(&self, name: &str) -> io::Result<String> {
        self.read(format!("report-templates/{}.md", safe_component(name)?))
    }
    pub fn skill(&self, id: &str) -> io::Result<String> {
        self.read(format!("skills/{}/SKILL.md", safe_component(id)?))
    }
    pub fn tools_json(&self) -> io::Result<String> {
        self.read("tools.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> Resources {
        Resources::from_dirs(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")])
    }

    #[test]
    fn loads_everything_the_composer_needs() {
        let r = repo();
        let profiles = r.profiles().unwrap();
        assert_eq!(profiles.len(), 5);
        for p in &profiles {
            assert!(!r.agent_source(p).unwrap().is_empty(), "{}", p.name);
            assert!(!r.base(&p.base).unwrap().is_empty());
            assert!(!r.report_template(&p.report_template).unwrap().is_empty(), "{}", p.report_template);
        }
        for c in cortex_domain::Competency::ALL {
            assert!(!r.competency(c.as_str()).unwrap().is_empty());
        }
        assert!(!r.protocol("worker").unwrap().is_empty());
        assert!(!r.protocol("consultant").unwrap().is_empty());
        assert!(!r.verification("read-only").unwrap().is_empty());
        assert!(!r.skill("orchestrator").unwrap().is_empty());
        assert!(r.tools_json().unwrap().contains("\"tools\""));
    }
    #[test]
    fn rejects_path_traversal_and_reports_missing() {
        let r = repo();
        assert!(r.skill("../agents").is_err());
        assert!(r.competency("a/b").is_err());
        assert_eq!(r.skill("nope").unwrap_err().kind(), io::ErrorKind::NotFound);
    }
    #[test]
    fn locate_order_includes_system_install_dir() {
        let home = Home::new("/nonexistent-home-for-test");
        let dirs = Resources::default_dirs(&home);
        assert_eq!(dirs[0], home.resources_dir());
        assert_eq!(dirs[1], PathBuf::from(SYSTEM_RESOURCES_DIR));
        assert_eq!(dirs[1], PathBuf::from("/usr/lib/cortex-workspace-next/resources"));
        assert!(dirs[2].ends_with("resources"));
        assert_eq!(dirs.len(), 3);
    }

    #[test]
    fn user_override_wins() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("agents/competencies")).unwrap();
        std::fs::write(d.path().join("agents/competencies/testing.md"), "override").unwrap();
        let r = Resources::from_dirs(vec![d.path().to_path_buf(), PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")]);
        assert_eq!(r.competency("testing").unwrap(), "override");
        assert_ne!(r.competency("security").unwrap(), "override");
    }
}

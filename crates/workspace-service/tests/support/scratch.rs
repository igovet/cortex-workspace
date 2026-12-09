//! Disk-backed fixture scratch outside every Git work tree and project marker, shared by
//! the integration tests that need a short Unix-socket-safe root. Never the system `/tmp`,
//! `/var/tmp` or `/dev/shm` (orchestration never writes there; the sandbox refuses it).
#![allow(dead_code)]

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Inside a Git work tree or below a Cortex project marker. A marker at an ancestor (a home
/// directory that is itself a Cortex project) does not count when the path continues through
/// that ancestor's top-level `.tmp` or `.cache/cortex-scratch`, as the owner-storage guards
/// accept (`cortex_core::project_tmp::path_in_scratch_of`).
fn inside_project(path: &Path) -> bool {
    let in_scratch_of = |dir: &Path| {
        let Ok(rest) = path.strip_prefix(dir) else {
            return false;
        };
        let mut parts = rest.components().map(|c| c.as_os_str().to_owned());
        match parts.next() {
            Some(first) if first == ".tmp" => true,
            Some(first) if first == ".cache" => parts.next().is_some_and(|s| s == "cortex-scratch"),
            _ => false,
        }
    };
    path.ancestors().any(|dir| {
        dir.join(".git").symlink_metadata().is_ok()
            || ([".cortex", ".cortex-dev"]
                .iter()
                .any(|marker| dir.join(marker).symlink_metadata().is_ok())
                && !in_scratch_of(dir))
    })
}

fn system_temp(path: &Path) -> bool {
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .any(|system| path.starts_with(system))
}

fn pick(
    temp: PathBuf,
    explicit: Option<PathBuf>,
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    let absolute = |p: PathBuf| p.is_absolute().then_some(p);
    let candidates = [
        Some(temp.clone()),
        explicit.and_then(absolute),
        xdg.and_then(absolute).map(|p| p.join("cortex-scratch")),
        home.and_then(absolute)
            .map(|p| p.join(".cache/cortex-scratch")),
    ];
    let mut rejected = Vec::new();
    for dir in candidates.into_iter().flatten() {
        if system_temp(&dir) {
            rejected.push(format!("{} (system temp)", dir.display()));
            continue;
        }
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .is_ok();
        if made && dir.is_dir() && !inside_project(&dir) {
            return dir;
        }
        rejected.push(format!(
            "{} (made {made}, inside project {})",
            dir.display(),
            inside_project(&dir)
        ));
    }
    panic!(
        "no disk-backed scratch outside every project: set CORTEX_TEST_SCRATCH; rejected {rejected:?}"
    );
}

/// The first of `TMPDIR`, `CORTEX_TEST_SCRATCH`, `$XDG_CACHE_HOME/cortex-scratch` and
/// `~/.cache/cortex-scratch` that is a writable directory outside every project and the
/// system temp directories.
pub fn scratch_parent() -> PathBuf {
    // The hermetic module replaces HOME and the XDG roots with private ones before `main`
    // and keeps the originals under `CORTEX_TEST_REAL_*`.
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    pick(
        std::env::temp_dir(),
        var("CORTEX_TEST_SCRATCH"),
        var("CORTEX_TEST_REAL_XDG_CACHE_HOME").or_else(|| var("XDG_CACHE_HOME")),
        var("CORTEX_TEST_REAL_HOME").or_else(|| var("HOME")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_scratch_is_not_system_temp_or_project() {
        let dir = scratch_parent();
        assert!(!system_temp(&dir), "{}", dir.display());
        assert!(!inside_project(&dir), "{}", dir.display());
    }

    #[test]
    fn never_system_temp_or_project() {
        let dir = pick(
            PathBuf::from("/tmp"),
            std::env::var_os("CORTEX_TEST_SCRATCH").map(PathBuf::from),
            std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        );
        assert!(!system_temp(&dir), "{}", dir.display());
        assert!(!inside_project(&dir), "{}", dir.display());
    }
}

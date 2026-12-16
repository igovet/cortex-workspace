//! Sandbox policy for `command_run`: read-only roles run under bubblewrap with the whole filesystem read-only.
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sandbox {
    None,
    ReadOnly,
}

/// Only a writing (general, execution-stage) worker on a writable node runs unsandboxed.
pub fn decide(profile: &str, stage: &str, node_read_only: bool) -> Sandbox {
    if profile == "worker-general" && stage == "execution" && !node_read_only {
        Sandbox::None
    } else {
        Sandbox::ReadOnly
    }
}

/// `bwrap` argv: read-only root, private /tmp (the project is re-bound read-only when it lives under /tmp).
pub fn bwrap_argv(bwrap: &str, project_root: &Path, cwd: &Path, argv: &[String]) -> Vec<String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut v: Vec<String> =
        ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"].map(String::from).to_vec();
    if project_root.starts_with("/tmp") {
        v.extend(["--ro-bind".to_string(), s(project_root), s(project_root)]);
    }
    v.extend(["--unshare-pid", "--die-with-parent", "--chdir"].map(String::from));
    v.push(s(cwd));
    v.push("--".into());
    v.extend(argv.iter().cloned());
    let mut out = vec![bwrap.to_string()];
    out.extend(v);
    out
}

pub fn find_bwrap() -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .chain([PathBuf::from("/usr/bin")])
        .map(|d| d.join("bwrap"))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_writing_workers_are_unsandboxed() {
        assert_eq!(decide("worker-general", "execution", false), Sandbox::None);
        assert_eq!(decide("worker-general", "execution", true), Sandbox::ReadOnly);
        assert_eq!(decide("worker-general", "review", false), Sandbox::ReadOnly);
        for p in ["worker-explorer", "worker-code-reviewer", "worker-build-verification", "worker-senior-consultant", "unknown"] {
            assert_eq!(decide(p, "execution", false), Sandbox::ReadOnly, "{p}");
        }
    }

    #[test]
    fn bwrap_argv_shape() {
        let a = bwrap_argv("/usr/bin/bwrap", Path::new("/home/u/p"), Path::new("/home/u/p/sub"), &["ls".into(), "-l".into()]);
        let joined = a.join(" ");
        assert_eq!(
            joined,
            "/usr/bin/bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --unshare-pid --die-with-parent --chdir /home/u/p/sub -- ls -l"
        );
        let t = bwrap_argv("bwrap", Path::new("/tmp/proj"), Path::new("/tmp/proj"), &["x".into()]).join(" ");
        assert!(t.contains("--tmpfs /tmp --ro-bind /tmp/proj /tmp/proj --unshare-pid"), "{t}");
    }
}

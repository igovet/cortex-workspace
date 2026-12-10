//! Subprocess and filesystem helpers for the build path.

use crate::json::Res;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run a command to completion with a deadline; a non-zero exit or timeout is an error.
pub fn run(command: &mut Command, timeout: Duration) -> Res<()> {
    let label = format!("{:?}", command.get_program());
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {label}: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(format!("{label} failed: {status}")),
            None if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{label} timed out"));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

pub fn output(command: &mut Command) -> Res<String> {
    let label = format!("{:?}", command.get_program());
    let out = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot start {label}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{label} failed: {}", out.status));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{label} output is not UTF-8"))
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
}

pub fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.permissions().mode())
        .unwrap_or(0)
}

pub fn chmod(path: &Path, mode: u32) -> Res<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

/// `shutil.copytree`; with `preserve_symlinks` links are copied as links, otherwise followed.
pub fn copy_tree(src: &Path, dst: &Path, preserve_symlinks: bool) -> Res<()> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src)
        .map_err(|e| format!("cannot read {}: {e}", src.display()))?
        .flatten()
    {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() && preserve_symlinks {
            let target = fs::read_link(&from).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(target, &to).map_err(|e| e.to_string())?;
        } else if from.is_dir() {
            copy_tree(&from, &to, preserve_symlinks)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// A uniquely named scratch directory removed on drop.
pub struct TempDir(pub PathBuf);

/// Whether `path` is unusable as test scratch because it lies below a project: an ancestor
/// holds `.git` (a Git work tree), or `.cortex` / `.cortex-dev` (the owner-root guards refuse
/// storage below such a directory) and the path does not continue through that ancestor's
/// Cortex scratch root, `.tmp` or `.cache/cortex-scratch` (the same exemption as
/// `cortex_core::project_tmp::path_in_scratch_of`).
pub fn inside_git(path: &Path) -> bool {
    let in_scratch_of = |ancestor: &Path| {
        let Ok(rest) = path.strip_prefix(ancestor) else {
            return false;
        };
        let mut parts = rest.components().map(|c| c.as_os_str());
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

/// Whether a temp directory cannot hold test fixtures: it is inside a project (`inside_git`)
/// or is the system `/tmp`, `/var/tmp` or `/dev/shm`, which may be memory-backed (the store
/// refuses tmpfs) and which orchestration never writes to.
pub fn unsuitable_scratch(path: &Path) -> bool {
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .any(|system| path.starts_with(system))
        || inside_git(path)
}

/// The directory scratch for this tool's tests is made in. The suites assert that their
/// fixtures lie outside every project (storage roots below one are refused, and the store
/// refuses tmpfs), so a temp directory inside a checkout (the orchestration runtime points
/// `TMPDIR` at the project's own `.tmp`) is replaced by the first of `CORTEX_TEST_SCRATCH`,
/// `$XDG_CACHE_HOME/cortex-scratch` and `~/.cache/cortex-scratch` that is a writable
/// directory outside every Git work tree and project marker (a home directory that is itself
/// a Cortex project is accepted through its `.cache/cortex-scratch`, see `inside_git`). Never
/// the system `/tmp`. With none qualifying the inherited temp directory is kept: it is the
/// runtime's scratch inside the checkout, which the owner-storage guards accept.
///
pub fn scratch_parent() -> Res<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let temp = std::env::temp_dir();
    if !unsuitable_scratch(&temp) {
        return Ok(temp);
    }
    let var = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let candidates = [
        var("CORTEX_TEST_SCRATCH"),
        var("XDG_CACHE_HOME").map(|p| p.join("cortex-scratch")),
        var("HOME").map(|p| p.join(".cache/cortex-scratch")),
    ];
    for dir in candidates.into_iter().flatten() {
        let made = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .is_ok();
        let writable = made && dir.is_dir() && fs::read_dir(&dir).is_ok();
        if writable && !inside_git(&dir) {
            return Ok(dir);
        }
    }
    Ok(temp)
}

impl TempDir {
    pub fn new(prefix: &str) -> Res<TempDir> {
        Self::new_in(&scratch_parent()?, prefix)
    }

    pub fn new_in(parent: &Path, prefix: &str) -> Res<TempDir> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = parent.join(format!("{prefix}{}-{nanos}", std::process::id()));
        fs::create_dir(&path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        Ok(TempDir(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::*;

    /// A directory below a checkout is inside Git; scratch made through `new_in` keeps the
    /// given parent and is removed on drop. The system temp directories are never chosen
    /// here, so no fixture needs `/tmp`.
    #[test]
    fn scratch_inside_a_checkout_is_detected_and_a_given_parent_is_kept() {
        let base = TempDir::new("xtask-scratch-test-").unwrap();
        let checkout = base.0.join("checkout");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        fs::create_dir_all(checkout.join(".tmp/command-1")).unwrap();
        assert!(inside_git(&checkout.join(".tmp/command-1")));
        assert!(!inside_git(&base.0.join("plain")) || inside_git(&base.0));
        let made = TempDir::new_in(&checkout.join(".tmp"), "fixture-").unwrap();
        let path = made.0.clone();
        assert!(path.starts_with(checkout.join(".tmp")));
        drop(made);
        assert!(!path.exists());
        assert!(!crate::proc::scratch_parent()
            .unwrap()
            .starts_with("/var/tmp"));
    }
}

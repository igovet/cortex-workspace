//! The service's own temporary directory.
//!
//! Work done for a project (commands, engine sessions, verification, MCP servers) uses the
//! project's `.tmp` (`cortex_core::project_tmp`). Everything else the service creates under
//! the process temp directory (`std::env::temp_dir`) and the child processes that inherit
//! its environment must not reach the system `/tmp` or `/var/tmp` either, so at start the
//! service points `TMPDIR`, `TMP` and `TEMP` at a private directory below its own state
//! directory. Leftovers older than a day (a service that was killed) are removed.
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The directory's name inside the state directory.
pub const DIRECTORY: &str = "tmp";
/// Leftover entries older than this are removed when the service starts.
pub const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Create (or verify) `<state_dir>/tmp` as a private directory and remove stale leftovers.
pub fn prepare(state_dir: &Path) -> io::Result<PathBuf> {
    prepare_at(state_dir, SystemTime::now())
}

fn prepare_at(state_dir: &Path, now: SystemTime) -> io::Result<PathBuf> {
    if !state_dir.is_absolute() {
        return Err(io::Error::other("service_tmp_state_invalid"));
    }
    // The state directory may not exist yet on a first start; it is private either way.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    if !fs::metadata(state_dir)?.is_dir() {
        return Err(io::Error::other("service_tmp_state_invalid"));
    }
    let path = state_dir.join(DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::other("service_tmp_unsafe"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    }
    for entry in fs::read_dir(&path)?.flatten() {
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_AFTER);
        if !stale {
            continue;
        }
        let leftover = entry.path();
        // Never follow a link; a directory may hold read-only content.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = make_writable(&leftover);
            let _ = fs::remove_dir_all(&leftover);
        } else {
            let _ = fs::remove_file(&leftover);
        }
    }
    Ok(path)
}

fn make_writable(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)?.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = make_writable(&entry.path());
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// Point this process's (and so every child's) temp variables at `<state_dir>/tmp`. Call
/// once at start, before the service spawns work. An unusable directory fails the start:
/// falling back to the system temp would break the rule.
pub fn adopt(state_dir: &Path) -> io::Result<PathBuf> {
    let path = prepare(state_dir)?;
    for name in ["TMPDIR", "TMP", "TEMP"] {
        std::env::set_var(name, &path);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "service-tmp-{name}-{}-{}",
            std::process::id(),
            crate::identity().unwrap()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn the_directory_is_private_and_stale_leftovers_are_removed() {
        let base = state("stale");
        let tmp = prepare(&base).unwrap();
        assert_eq!(tmp, base.join("tmp"));
        assert_eq!(
            fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::create_dir_all(tmp.join("old-dir/sub")).unwrap();
        fs::write(tmp.join("old-dir/sub/file"), "x").unwrap();
        fs::set_permissions(tmp.join("old-dir/sub"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::write(tmp.join("old-file"), "x").unwrap();
        fs::write(tmp.join("fresh-file"), "x").unwrap();
        // Two days on: everything created now counts as stale except what is newer than now.
        let later = SystemTime::now() + Duration::from_secs(2 * 24 * 60 * 60);
        prepare_at(&base, later).unwrap();
        assert!(!tmp.join("old-dir").exists() && !tmp.join("old-file").exists());
        // Without time passing nothing is removed.
        fs::write(tmp.join("fresh-file"), "x").unwrap();
        prepare(&base).unwrap();
        assert!(tmp.join("fresh-file").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_link_or_a_loose_directory_is_handled_safely() {
        let base = state("unsafe");
        let elsewhere = state("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, base.join("tmp")).unwrap();
        assert!(prepare(&base).is_err());
        fs::remove_file(base.join("tmp")).unwrap();
        fs::create_dir(base.join("tmp")).unwrap();
        fs::set_permissions(base.join("tmp"), fs::Permissions::from_mode(0o755)).unwrap();
        prepare(&base).unwrap();
        assert_eq!(
            fs::metadata(base.join("tmp")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(prepare(Path::new("relative")).is_err());
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&elsewhere);
    }
}

//! The package activation hold, as the running service observes it.
//!
//! A Debian upgrade holds this service's user unit with a runtime mask
//! (`systemctl --user mask --runtime <unit>`: a `/dev/null` link in
//! `$XDG_RUNTIME_DIR/systemd/user`) before it stops the service and replaces its files
//! (`packaging/debian/preinst`, `prerm`). Engines and commands run in transient scopes
//! bound to the unit (`BindsTo=<unit>`), so while the unit is masked the user manager
//! refuses every new scope. The outgoing service must not spend start, recovery or
//! fallback attempts on those refusals: a start waits until the hold is lifted (or the
//! service is stopped and its replacement recovers the work).

use std::path::{Path, PathBuf};

/// The `NATIVE_RESOURCE_WAITING` reason of a start waiting out the hold.
pub(crate) const REASON: &str = "service_upgrade_hold";

/// The user unit this process runs in, from its cgroup (`…/<unit>.service`).
fn unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let leaf = path.rsplit('/').next()?;
    (leaf.ends_with(".service") && !leaf.contains(['/', '\0'])).then(|| leaf.to_owned())
}

/// The unit directories whose `/dev/null` link masks a user unit: the runtime mask the
/// upgrade hold places, the owner's persistent mask and the administrator's.
fn mask_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        directories.push(Path::new(&runtime).join("systemd/user"));
    }
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(config) => directories.push(Path::new(&config).join("systemd/user")),
        None => {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                directories.push(Path::new(&home).join(".config/systemd/user"));
            }
        }
    }
    directories.push(PathBuf::from("/etc/systemd/user"));
    directories
}

/// Whether `unit` is masked in one of `directories` (a link to `/dev/null`).
fn masked_in(unit: &str, directories: &[PathBuf]) -> bool {
    directories.iter().any(|directory| {
        std::fs::read_link(directory.join(unit))
            .is_ok_and(|target| target == Path::new("/dev/null"))
    })
}

/// Whether this service's unit is masked now, so the user manager refuses new scopes
/// bound to it. False outside a systemd user unit (no scope is bound to a unit then).
pub(crate) fn held() -> bool {
    unit().is_some_and(|unit| masked_in(&unit, &mask_directories()))
}

/// Whether an engine's start stderr is the user manager refusing its scope because the
/// unit it binds to is masked (`systemd-run`: "Failed to start transient scope unit:
/// Unit <unit> is masked.").
pub(crate) fn refused_scope(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains("Failed to start transient scope unit")
            && line.contains("Unit ")
            && line.trim_end().ends_with("is masked.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dev_null_link_masks_the_unit_and_anything_else_does_not() {
        let root =
            std::env::temp_dir().join(format!("service-hold-{}", crate::identity().unwrap()));
        let runtime = root.join("runtime/systemd/user");
        let config = root.join("config/systemd/user");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let directories = [runtime.clone(), config.clone()];
        let unit = "cortex-workspace.service";
        assert!(!masked_in(unit, &directories), "no link, no hold");
        // An enabled unit's link points at the unit file, not at /dev/null.
        std::os::unix::fs::symlink("/usr/lib/systemd/user/x.service", config.join(unit)).unwrap();
        assert!(!masked_in(unit, &directories));
        // `mask --runtime` (the upgrade hold).
        std::os::unix::fs::symlink("/dev/null", runtime.join(unit)).unwrap();
        assert!(masked_in(unit, &directories));
        assert!(
            !masked_in("cortex-workspace-dev.service", &directories),
            "per unit"
        );
        std::fs::remove_file(runtime.join(unit)).unwrap();
        assert!(!masked_in(unit, &directories), "unmask --runtime lifts it");
        std::fs::remove_file(config.join(unit)).unwrap();
        // The owner's persistent mask.
        std::os::unix::fs::symlink("/dev/null", config.join(unit)).unwrap();
        assert!(masked_in(unit, &directories));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_masked_scope_refusal_is_recognized() {
        assert!(refused_scope(
            "Failed to start transient scope unit: Unit cortex-workspace.service is masked.\n"
        ));
        assert!(refused_scope(
            "warning: x\nFailed to start transient scope unit: Unit cortex-workspace-dev.service is masked."
        ));
        assert!(!refused_scope(
            "Failed to start transient scope unit: Unit cortex-workspace.service not found."
        ));
        assert!(!refused_scope("Error: the repository is masked."));
        assert!(!refused_scope(""));
    }
}

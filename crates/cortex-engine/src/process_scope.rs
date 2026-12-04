//! Host-level isolation for engine children.
//!
//! Engines are untrusted in their resource use.  When the current user systemd
//! is available, put each engine in a sibling transient scope so OOMD cannot
//! stop the coordinator unit with it.  The capability probe uses the complete
//! property set; a partial `systemd-run --scope` probe is not sufficient.

use std::{path::Path, process::Command, sync::OnceLock};

const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";

fn mem_total() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = text.lines().find_map(|line| {
        line.strip_prefix("MemTotal:")?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()
    })?;
    Some(kb * 1024)
}

fn service_unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let leaf = path.rsplit('/').next()?;
    (leaf.ends_with(".service") && !leaf.contains(['\'', ' '])).then(|| leaf.to_owned())
}

fn args(total: u64, unit: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--user".into(),
        "--scope".into(),
        "--collect".into(),
        "--quiet".into(),
        "-p".into(),
        "OOMPolicy=continue".into(),
        "-p".into(),
        "CPUWeight=20".into(),
        "--nice=10".into(),
        "-p".into(),
        format!("MemoryHigh={}", total / 100 * 60),
        "-p".into(),
        format!("MemoryMax={}", total / 100 * 75),
    ];
    if let Some(unit) = unit {
        args.extend([
            "-p".into(),
            format!("BindsTo={unit}"),
            "-p".into(),
            format!("After={unit}"),
        ]);
    }
    args
}

fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let Some(total) = mem_total() else {
            return false;
        };
        if !Path::new(SYSTEMD_RUN).exists() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            return false;
        }
        Command::new(SYSTEMD_RUN)
            .args(args(total, service_unit().as_deref()))
            .args(["--", "/bin/true"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Select the scope only when the environment that will actually be passed to
/// the child can reach the current user's manager. `Command::env_clear()` is
/// applied by callers after this function returns, so probing the parent
/// process alone is not sufficient.
pub(crate) fn launcher_for_environment(
    executable: &Path,
    preserve_payload_transport: bool,
) -> (Command, bool) {
    if available() {
        let mut command = Command::new(SYSTEMD_RUN);
        command.args(args(mem_total().unwrap_or(0), service_unit().as_deref()));
        command.arg("--").arg("/usr/bin/env");
        if !preserve_payload_transport {
            command.args(["-u", "DBUS_SESSION_BUS_ADDRESS", "-u", "XDG_RUNTIME_DIR"]);
        }
        command.arg(executable);
        (command, true)
    } else {
        (Command::new(executable), false)
    }
}

/// `env_clear()` is intentionally applied by callers to the payload allowlist.
/// Restore the two transport variables only on the systemd-run client itself;
/// they are not placed in the payload environment or in argv.
pub(crate) fn apply_launcher_transport_env(command: &mut Command, scoped: bool) {
    if !scoped {
        return;
    }
    for key in ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_scope_contains_resource_and_lifetime_guards() {
        let rendered = args(100_000_000_000, Some("cortex-workspace.service")).join(" ");
        assert!(rendered.contains("MemoryHigh=60000000000"));
        assert!(rendered.contains("MemoryMax=75000000000"));
        assert!(rendered.contains("OOMPolicy=continue"));
        assert!(rendered.contains("BindsTo=cortex-workspace.service"));
        assert!(rendered.contains("After=cortex-workspace.service"));
    }
}

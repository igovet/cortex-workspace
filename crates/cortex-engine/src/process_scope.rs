//! Host-level isolation for engine children.
//!
//! Engines are untrusted in their resource use.  When the current user systemd
//! is available, put each engine in a sibling transient scope so OOMD cannot
//! stop the coordinator unit with it.  The capability probe uses the complete
//! property set; a partial `systemd-run --scope` probe is not sufficient.

use std::{collections::BTreeMap, path::Path, process::Command, sync::OnceLock};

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
        "--expand-environment=no".into(),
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
    static AVAILABLE: OnceLock<()> = OnceLock::new();
    if AVAILABLE.get().is_some() {
        return true;
    }
    let supported = (|| {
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
    })();
    if supported {
        AVAILABLE.get_or_init(|| ());
    }
    supported
}

pub(crate) fn launcher_for_engine(
    executable: &Path,
    payload: &BTreeMap<String, String>,
) -> crate::Result<Command> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let managed = cgroup.lines().any(|line| {
        line.strip_prefix("0::").is_some_and(|group| {
            group.split('/').any(|part| {
                matches!(part, "cortex-workspace.service" | "cortex-workspace-dev.service")
            })
        })
    });
    require_engine_scope(managed, build_launcher(executable, payload, available))
}

fn require_engine_scope(
    managed: bool,
    (command, scoped): (Command, bool),
) -> crate::Result<Command> {
    if managed && !scoped {
        return Err(crate::Error::Refused("engine_scope_unavailable"));
    }
    Ok(command)
}

/// Keep the current user manager's transport on the scope client. The
/// payload receives exactly its requested transport keys. A custom endpoint
/// must neither select another manager nor appear in command-line arguments.
pub(crate) fn launcher_for_environment(
    executable: &Path,
    payload: &BTreeMap<String, String>,
) -> Command {
    build_launcher(executable, payload, available).0
}

fn build_launcher(
    executable: &Path,
    payload: &BTreeMap<String, String>,
    supported: impl FnOnce() -> bool,
) -> (Command, bool) {
    let transport =
        ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"].map(|key| (key, std::env::var_os(key)));
    let custom = transport.iter().any(|(key, host)| {
        payload
            .get(*key)
            .is_some_and(|value| Some(std::ffi::OsStr::new(value)) != host.as_deref())
    });
    if !custom && !payload.contains_key("INVOCATION_ID") && supported() {
        let mut command = Command::new(SYSTEMD_RUN);
        command.args(args(mem_total().unwrap_or(0), service_unit().as_deref()));
        command.args(["--", "/usr/bin/env", "-u", "INVOCATION_ID"]);
        command.env_clear().envs(payload);
        for (key, host) in transport {
            if !payload.contains_key(key) {
                if let Some(value) = host {
                    command.env(key, value);
                    command.args(["-u", key]);
                }
            }
        }
        command.arg(executable);
        (command, true)
    } else {
        let mut command = Command::new(executable);
        command.env_clear().envs(payload);
        (command, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_receives_each_requested_transport_key_and_value_privately() {
        let keys = ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"];
        for custom in [false, true] {
            for mask in 0..4 {
                let mut payload = BTreeMap::new();
                for (i, key) in keys.iter().enumerate() {
                    if mask & (1 << i) != 0 {
                        if custom {
                            payload.insert((*key).to_owned(), format!("custom-{i}-private"));
                        } else if let Ok(value) = std::env::var(key) {
                            payload.insert((*key).to_owned(), value);
                        }
                    }
                }
                let exe = Path::new("/usr/bin/env");
                let mut command = launcher_for_environment(exe, &payload);
                let direct = custom && mask != 0;
                if direct {
                    assert_eq!(command.get_program(), exe);
                } else if available() {
                    assert_eq!(command.get_program(), SYSTEMD_RUN);
                }
                assert!(command.get_args().all(|arg| payload
                    .values()
                    .all(|v| arg.to_str().is_none_or(|a| !a.contains(v.as_str())))));
                let out = command.arg("-0").output().unwrap();
                assert!(out.status.success());
                let expected: std::collections::BTreeSet<_> = payload
                    .iter()
                    .map(|(k, v)| format!("{k}={v}").into_bytes())
                    .collect();
                let actual: std::collections::BTreeSet<_> = out
                    .stdout
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect();
                assert!(
                    actual == expected,
                    "transport mismatch for mask {mask}, custom={custom}"
                );
            }
        }
    }

    #[test]
    fn engine_scope_unavailable_never_falls_back_in_controller_unit() {
        let exe = Path::new("/bin/true");
        let env = BTreeMap::new();
        assert!(matches!(
            require_engine_scope(true, build_launcher(exe, &env, || false)),
            Err(crate::Error::Refused("engine_scope_unavailable"))
        ));
        let direct = require_engine_scope(false, build_launcher(exe, &env, || false)).unwrap();
        assert_eq!(direct.get_program(), exe);
        let scoped = require_engine_scope(true, build_launcher(exe, &env, || true)).unwrap();
        assert_eq!(scoped.get_program(), SYSTEMD_RUN);
    }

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

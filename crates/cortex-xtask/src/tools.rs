//! `shlibdeps` build helper.

use crate::json::Res;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LOADER: &str = "/lib64/ld-linux-x86-64.so.2";
const CANONICAL_LOADER: &str = "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2";

/// Remove the unconditional dpkg diversion notices of Ubuntu's merged-/usr libc6 alias.
pub fn diagnostics(stderr: &str, known_alias: bool) -> (String, usize) {
    let mut stderr = stderr.to_string();
    let mut count = 0;
    if known_alias {
        for (direction, path) in [
            ("from", LOADER.to_string()),
            ("to", format!("{LOADER}.usr-is-merged")),
        ] {
            let notice = format!(
                "dpkg-shlibdeps: warning: diversions involved - output may be incorrect\n diversion by libc6 {direction}: {path}\n"
            );
            count += stderr.matches(&notice).count();
            stderr = stderr.replace(&notice, "");
        }
    }
    (stderr, count)
}

pub fn shlibdeps(target: &Path) -> Res<i32> {
    let stage = Path::new("debian/cortex-workspace");
    fs::create_dir_all(stage.join("DEBIAN")).map_err(|e| e.to_string())?;
    let binaries = stage.join("usr/bin");
    fs::create_dir_all(&binaries).map_err(|e| e.to_string())?;
    let names = ["cortex-workspace-desktop", "workspace-service"];
    for name in names {
        fs::copy(target.join("release").join(name), binaries.join(name))
            .map_err(|e| format!("copy {name}: {e}"))?;
    }
    let result = Command::new("dpkg-shlibdeps")
        .arg("-O")
        .args(
            names
                .iter()
                .map(|n| format!("-e{}", binaries.join(n).display())),
        )
        .output()
        .map_err(|e| format!("cannot start dpkg-shlibdeps: {e}"))?;
    let loader = Path::new(LOADER);
    let alias = loader.is_symlink()
        && loader.canonicalize().ok().as_deref() == Some(Path::new(CANONICAL_LOADER));
    let code = result.status.code().unwrap_or(1);
    let (stderr, count) = diagnostics(&String::from_utf8_lossy(&result.stderr), alias && code == 0);
    print!("{}", String::from_utf8_lossy(&result.stdout));
    eprint!("{stderr}");
    if count > 0 {
        eprintln!("Ubuntu libc6 merged-/usr alias exceptions applied: {count} (see docs/project/verification.md).");
    }
    Ok(code)
}

pub fn default_target() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/build/target"))
}

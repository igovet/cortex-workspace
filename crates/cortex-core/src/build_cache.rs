//! Build-cache reuse for the isolated copies of a project.
//!
//! A worker's assignment copy is a fresh checkout, so a naive build there repeats a full
//! dependency build or install. The runtime detects the toolchains a project uses from
//! the files in the checkout (no project is hard-coded), seeds ignored dependency output
//! from the base checkout into the copy, and composes environment variables for every
//! command it launches there, so models need not know about any of it.
//!
//! Invariants:
//! * A writable directory is never shared between two copies. Seeding makes an
//!   independent copy (`cp -a --reflink=auto`, copy-on-write where the filesystem has
//!   it) into a sibling name and renames it into place. Hard links are never used:
//!   Cargo and npm rewrite some files in place.
//! * Rust uses no shared `CARGO_TARGET_DIR` (it would serialize parallel builds on
//!   Cargo's build-directory lock). `CARGO_HOME` stays the default shared download cache.
//! * Package-manager download caches (pip, Go module cache, Gradle user home) keep their
//!   user-level default when it is usable; otherwise a bounded per-project directory
//!   under `<project>/.tmp/cache` is configured. Never an environment.
//! * Everything is best effort and bounded: a failed seed leaves the copy without the
//!   directory and the ordinary build proceeds.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

/// Name of the per-project cache directory below the project's `.tmp`.
pub const CACHE_DIRECTORY: &str = "cache";
/// Upper bound of the per-project download caches before the oldest files are evicted.
pub const CACHE_CAP_BYTES: u64 = 4 << 30;
/// Largest directory copied when the filesystem cannot clone (a full copy).
pub const COPY_CAP_BYTES: u64 = 2 << 30;
/// Largest directory cloned copy-on-write.
pub const CLONE_CAP_BYTES: u64 = 32 << 30;
const ENTRY_LIMIT: u64 = 2_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeManager {
    Npm,
    Pnpm,
    Yarn,
}

impl NodeManager {
    fn lockfile(self) -> &'static str {
        match self {
            Self::Npm => "package-lock.json",
            Self::Pnpm => "pnpm-lock.yaml",
            Self::Yarn => "yarn.lock",
        }
    }
}

/// Toolchains found in a checkout. Paths are relative to the checkout root (`""` is the
/// root itself); only the root and its direct, non-hidden subdirectories are examined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detected {
    /// Directories with a `Cargo.toml` or `Cargo.lock`.
    pub rust: Vec<PathBuf>,
    /// Directories with a `package.json`, with their lockfile kind (npm when absent).
    pub node: Vec<(PathBuf, NodeManager)>,
    pub python: bool,
    pub go: bool,
    pub gradle: bool,
}

impl Detected {
    pub fn is_empty(&self) -> bool {
        self.rust.is_empty() && self.node.is_empty() && !self.python && !self.go && !self.gradle
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.rust.is_empty() {
            out.push("rust");
        }
        let kinds: BTreeSet<NodeManager> = self.node.iter().map(|(_, m)| *m).collect();
        for kind in kinds {
            out.push(match kind {
                NodeManager::Npm => "npm",
                NodeManager::Pnpm => "pnpm",
                NodeManager::Yarn => "yarn",
            });
        }
        if self.python {
            out.push("python");
        }
        if self.go {
            out.push("go");
        }
        if self.gradle {
            out.push("gradle");
        }
        out
    }
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn scan(dir: &Path, relative: &Path, found: &mut Detected, deep: bool) {
    if is_file(&dir.join("Cargo.toml")) || is_file(&dir.join("Cargo.lock")) {
        found.rust.push(relative.to_path_buf());
    }
    if is_file(&dir.join("package.json")) {
        let manager = if is_file(&dir.join("pnpm-lock.yaml")) {
            NodeManager::Pnpm
        } else if is_file(&dir.join("yarn.lock")) {
            NodeManager::Yarn
        } else {
            NodeManager::Npm
        };
        found.node.push((relative.to_path_buf(), manager));
    }
    if ["pyproject.toml", "requirements.txt", "setup.py", "Pipfile"]
        .iter()
        .any(|f| is_file(&dir.join(f)))
    {
        found.python = true;
    }
    if is_file(&dir.join("go.mod")) {
        found.go = true;
    }
    if [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]
    .iter()
    .any(|f| is_file(&dir.join(f)))
    {
        found.gradle = true;
    }
    if !deep {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = entries.flatten().collect();
    children.sort_by_key(fs::DirEntry::file_name);
    for entry in children.into_iter().take(512) {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with('.') || matches!(&*text, "node_modules" | "target" | "vendor") {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            scan(&entry.path(), &relative.join(&name), found, false);
        }
    }
}

/// Detect the toolchains of the checkout at `root` from its files.
pub fn detect(root: &Path) -> Detected {
    let mut found = Detected::default();
    scan(root, Path::new(""), &mut found, true);
    found
}

/// The per-project cache location: `<project>/.tmp/cache`.
pub fn cache_root(project: &Path) -> PathBuf {
    project
        .join(crate::project_tmp::DIRECTORY)
        .join(CACHE_DIRECTORY)
}

fn writable_dir(path: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    fs::metadata(path).is_ok_and(|m| m.is_dir())
        && unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0
}

/// Environment for commands run in a copy of `project`. `lookup` reads the inherited
/// environment and `home` is the user's home. A variable the environment already sets,
/// or whose user-level default directory is usable, is left alone.
pub fn environment(
    project: &Path,
    home: Option<&Path>,
    detected: &Detected,
    lookup: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<(String, OsString)> {
    let mut out: Vec<(String, OsString)> = Vec::new();
    let cache = cache_root(project);
    let mut download = |variable: &str, default: Option<PathBuf>, name: &str| {
        if lookup(variable).is_some_and(|v| !v.is_empty()) {
            return;
        }
        if default.as_deref().is_some_and(writable_dir) {
            return;
        }
        out.push((variable.into(), cache.join(name).into_os_string()));
    };
    if detected.python {
        download("PIP_CACHE_DIR", home.map(|h| h.join(".cache/pip")), "pip");
    }
    if detected.go {
        download("GOMODCACHE", home.map(|h| h.join("go/pkg/mod")), "go-mod");
    }
    if detected.gradle {
        download(
            "GRADLE_USER_HOME",
            home.map(|h| h.join(".gradle")),
            "gradle",
        );
    }
    if !detected.node.is_empty() && lookup("npm_config_prefer_offline").is_none() {
        out.push(("npm_config_prefer_offline".into(), "true".into()));
    }
    out
}

/// Create the cache directories named by `environment` (private, `0700`).
pub fn prepare_directories(env: &[(String, OsString)], project: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let root = cache_root(project);
    for (_, value) in env {
        let path = Path::new(value);
        if path.starts_with(&root) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
    }
    Ok(())
}

/// Evict the oldest files below the cache root until it holds at most `cap` bytes.
/// Returns the bytes removed. Best effort: unremovable entries are skipped.
pub fn prune(project: &Path, cap: u64) -> u64 {
    fn collect(
        dir: &Path,
        files: &mut Vec<(std::time::SystemTime, u64, PathBuf)>,
        budget: &mut u64,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                collect(&entry.path(), files, budget);
            } else if let Ok(modified) = meta.modified() {
                files.push((modified, meta.len(), entry.path()));
            }
        }
    }
    let mut files = Vec::new();
    let mut budget = ENTRY_LIMIT;
    collect(&cache_root(project), &mut files, &mut budget);
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= cap {
        return 0;
    }
    files.sort();
    let mut removed = 0;
    for (_, len, path) in files {
        if total <= cap {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total -= len;
            removed += len;
        }
    }
    removed
}

/// Size of `path` unless it exceeds `cap` (or the entry limit): `None` then.
fn size_within(path: &Path, cap: u64) -> Option<u64> {
    let mut total = 0u64;
    let mut seen = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            seen += 1;
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
            if seen > ENTRY_LIMIT || total > cap {
                return None;
            }
        }
    }
    Some(total)
}

fn free_bytes(path: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0)
        .then(|| (s.f_bavail as u128 * s.f_frsize as u128).min(u64::MAX as u128) as u64)
}

fn cp(flag: &str, from: &Path, to: &Path) -> bool {
    Command::new("cp")
        .args(["-a", flag, "--"])
        .arg(from)
        .arg(to)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a file of `from` can be cloned copy-on-write into the directory `into`
/// (the probe copy is removed). Observed with the real filesystems, not assumed.
pub fn reflink_supported(from: &Path, into: &Path) -> bool {
    let Some(sample) = fs::read_dir(from).ok().and_then(|d| {
        d.flatten()
            .find(|e| e.file_type().is_ok_and(|t| t.is_file()))
    }) else {
        return false;
    };
    let probe = into.join(format!(".cortex-reflink-probe-{}", std::process::id()));
    let ok = cp("--reflink=always", &sample.path(), &probe);
    let _ = fs::remove_file(&probe);
    ok
}

/// One independent copy of `source` as `destination`: copied beside it under a private
/// name, then renamed into place, so no partial directory is ever visible.
fn copy_into_place(source: &Path, destination: &Path) -> bool {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return false;
    };
    let temporary = parent.join(format!(
        ".{}.seeding-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temporary);
    if cp("--reflink=auto", source, &temporary) && fs::rename(&temporary, destination).is_ok() {
        return true;
    }
    let _ = fs::remove_dir_all(&temporary);
    false
}

fn absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::read(a), fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

/// A build holding Cargo's lock in `target` makes its content unsafe to copy.
fn target_idle(target: &Path) -> bool {
    use std::os::fd::AsRawFd;
    ["debug", "release", ""].iter().all(|profile| {
        let lock = target.join(profile).join(".cargo-lock");
        match fs::File::open(&lock) {
            Err(_) => true,
            Ok(file) => unsafe {
                let locked = libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0;
                if locked {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
                locked
            },
        }
    })
}

/// The compiler the base target was built with must be the current one.
fn rustc_matches(target: &Path) -> bool {
    let Ok(info) = fs::read_to_string(target.join(".rustc_info.json")) else {
        return false;
    };
    let Ok(out) = Command::new("rustc")
        .arg("-vV")
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find_map(|l| l.strip_prefix("commit-hash: "))
        .is_some_and(|hash| !hash.is_empty() && info.contains(hash))
}

/// What seeding did, one `(directory, outcome)` per candidate, for diagnostics.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Seeded(pub Vec<(String, &'static str)>);

/// Seed the Cargo target directory `to` (absent, in an existing directory) from the
/// idle base target `from`, under the same rules for every destination: the base
/// output exists, the compiler is the current one, no build holds its lock and the
/// copy fits. Returns the outcome label. Blocking.
pub fn seed_target(from: &Path, to: &Path) -> &'static str {
    let Some(parent) = to.parent() else {
        return "no_base_output";
    };
    if !fs::metadata(from).is_ok_and(|m| m.is_dir()) {
        return "no_base_output";
    }
    if !absent(to) {
        return "present";
    }
    if !target_idle(from) {
        return "base_build_running";
    }
    if !rustc_matches(from) {
        return "other_toolchain";
    }
    let clone = reflink_supported(from, parent);
    let cap = if clone {
        CLONE_CAP_BYTES
    } else {
        COPY_CAP_BYTES
    };
    let Some(size) = size_within(from, cap) else {
        return if clone {
            "too_large"
        } else {
            "too_large_without_reflink"
        };
    };
    if !clone && free_bytes(parent).is_none_or(|free| free < size.saturating_mul(2)) {
        return "no_space";
    }
    if copy_into_place(from, to) {
        if clone {
            "cloned"
        } else {
            "copied"
        }
    } else {
        "failed"
    }
}

/// Seed ignored dependency output from the base checkout into `copy`: Cargo `target`
/// directories and `node_modules`. Both are independent copies; a destination that
/// already exists is never touched. Blocking; run it off the async executor.
pub fn seed(base: &Path, copy: &Path, detected: &Detected) -> Seeded {
    let mut report = Seeded::default();
    if base == copy {
        return report;
    }
    for relative in &detected.rust {
        let (from, to) = (
            base.join(relative).join("target"),
            copy.join(relative).join("target"),
        );
        let label = format!(
            "{}target",
            relative.display().to_string()
                + if relative.as_os_str().is_empty() {
                    ""
                } else {
                    "/"
                }
        );
        let outcome = if fs::metadata(copy.join(relative)).is_ok_and(|m| m.is_dir()) {
            seed_target(&from, &to)
        } else {
            "no_base_output"
        };
        report.0.push((label, outcome));
    }
    for (relative, manager) in &detected.node {
        let (from, to) = (
            base.join(relative).join("node_modules"),
            copy.join(relative).join("node_modules"),
        );
        let label = format!(
            "{}node_modules",
            relative.display().to_string()
                + if relative.as_os_str().is_empty() {
                    ""
                } else {
                    "/"
                }
        );
        let outcome = (|| {
            if !fs::metadata(&from).is_ok_and(|m| m.is_dir())
                || !fs::metadata(copy.join(relative).join("package.json"))
                    .is_ok_and(|m| m.is_file())
            {
                return "no_base_output";
            }
            if !absent(&to) {
                return "present";
            }
            let lock = manager.lockfile();
            let lock_matches = is_file(&base.join(relative).join(lock))
                && same_file(
                    &base.join(relative).join(lock),
                    &copy.join(relative).join(lock),
                );
            if !lock_matches
                || (*manager == NodeManager::Npm && !is_file(&from.join(".package-lock.json")))
            {
                return "lockfile_differs";
            }
            let clone = reflink_supported(&from, copy.join(relative).as_path());
            let cap = if clone {
                CLONE_CAP_BYTES
            } else {
                COPY_CAP_BYTES
            };
            let Some(size) = size_within(&from, cap) else {
                return "too_large";
            };
            if !clone && free_bytes(copy).is_none_or(|free| free < size.saturating_mul(2)) {
                return "no_space";
            }
            if copy_into_place(&from, &to) {
                if clone {
                    "cloned"
                } else {
                    "copied"
                }
            } else {
                "failed"
            }
        })();
        report.0.push((label, outcome));
    }
    report
}

/// The runtime-generated fact for the worker capsule: which caches are configured.
pub fn summary(
    project: &Path,
    copy_root: Option<&Path>,
    home: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<OsString>,
) -> Value {
    let detected = detect(project);
    if detected.is_empty() {
        return json!({"toolchains":[],"configured":false});
    }
    let env = environment(project, home, &detected, lookup);
    let clone = copy_root.is_some_and(|c| {
        detected
            .rust
            .first()
            .is_some_and(|r| reflink_supported(&project.join(r).join("target"), c))
    });
    let mut entry = json!({
        "toolchains": detected.names(),
        "cache_root": cache_root(project).display().to_string(),
        "variables": env.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
        "seeded_from_base": ["cargo target", "node_modules"],
        "reflink": clone,
        "note": "Worker copies start from copies of the base checkout's dependency output and the shared download caches (CARGO_HOME, npm). Do not delete or clean them; each copy keeps its own writable target and node_modules.",
    });
    if detected.rust.is_empty() {
        entry["seeded_from_base"] = json!(["node_modules"]);
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir();
            let path = base.join(format!("{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn touch(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn none(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn detects_each_toolchain_from_files_only() {
        let d = Dir::new("detect");
        assert!(detect(&d.0).is_empty());
        touch(&d.0.join("Cargo.toml"), "");
        touch(&d.0.join("web/package.json"), "{}");
        touch(&d.0.join("web/pnpm-lock.yaml"), "");
        touch(&d.0.join("api/package.json"), "{}");
        touch(&d.0.join("api/yarn.lock"), "");
        touch(&d.0.join("pyproject.toml"), "");
        touch(&d.0.join("go.mod"), "");
        touch(&d.0.join("app/build.gradle.kts"), "");
        touch(&d.0.join("node_modules/x/package.json"), "{}");
        touch(&d.0.join(".hidden/package.json"), "{}");
        let found = detect(&d.0);
        assert_eq!(found.rust, vec![PathBuf::from("")]);
        assert_eq!(
            found.node,
            vec![
                (PathBuf::from("api"), NodeManager::Yarn),
                (PathBuf::from("web"), NodeManager::Pnpm)
            ]
        );
        assert!(found.python && found.go && found.gradle);
        assert_eq!(
            found.names(),
            ["rust", "pnpm", "yarn", "python", "go", "gradle"]
        );
        touch(&d.0.join("pkg/package.json"), "{}");
        touch(&d.0.join("pkg/package-lock.json"), "{}");
        assert!(detect(&d.0)
            .node
            .contains(&(PathBuf::from("pkg"), NodeManager::Npm)));
    }

    #[test]
    fn environment_is_composed_per_toolchain_and_respects_defaults() {
        let d = Dir::new("env");
        let home = d.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let project = d.0.join("project");
        let found = Detected {
            python: true,
            go: true,
            gradle: true,
            node: vec![(PathBuf::new(), NodeManager::Npm)],
            ..Default::default()
        };
        let env: std::collections::BTreeMap<_, _> =
            environment(&project, Some(&home), &found, &none)
                .into_iter()
                .collect();
        let cache = project.join(".tmp/cache");
        assert_eq!(env["PIP_CACHE_DIR"], cache.join("pip").into_os_string());
        assert_eq!(env["GOMODCACHE"], cache.join("go-mod").into_os_string());
        assert_eq!(
            env["GRADLE_USER_HOME"],
            cache.join("gradle").into_os_string()
        );
        assert_eq!(env["npm_config_prefer_offline"], OsString::from("true"));
        // A usable user-level default stays; an inherited variable stays.
        fs::create_dir_all(home.join(".cache/pip")).unwrap();
        let inherited = |name: &str| (name == "GOMODCACHE").then(|| OsString::from("/x"));
        let env: std::collections::BTreeMap<_, _> =
            environment(&project, Some(&home), &found, &inherited)
                .into_iter()
                .collect();
        assert!(!env.contains_key("PIP_CACHE_DIR") && !env.contains_key("GOMODCACHE"));
        assert!(env.contains_key("GRADLE_USER_HOME"));
        // Rust sets no shared target directory and no CARGO_HOME.
        let rust = Detected {
            rust: vec![PathBuf::new()],
            ..Default::default()
        };
        assert!(environment(&project, Some(&home), &rust, &none).is_empty());
        // Every configured directory is below the per-project cache, and is private.
        let env = environment(&project, None, &found, &none);
        fs::create_dir_all(&project).unwrap();
        prepare_directories(&env, &project).unwrap();
        assert!(cache.join("pip").is_dir() && cache.join("gradle").is_dir());
    }

    #[test]
    fn node_modules_are_copied_never_shared_and_only_for_the_same_lockfile() {
        let d = Dir::new("node");
        let (base, copy) = (d.0.join("base"), d.0.join("copy"));
        for root in [&base, &copy] {
            touch(&root.join("package.json"), "{}");
            touch(&root.join("package-lock.json"), "lock-1");
        }
        touch(&base.join("node_modules/.package-lock.json"), "{}");
        touch(&base.join("node_modules/dep/index.js"), "one");
        symlink("dep", base.join("node_modules/link")).unwrap();
        let found = detect(&base);
        let report = seed(&base, &copy, &found);
        assert_eq!(report.0.len(), 1);
        assert!(matches!(report.0[0].1, "cloned" | "copied"), "{report:?}");
        let seeded = copy.join("node_modules");
        assert!(seeded.join("dep/index.js").is_file());
        assert!(fs::symlink_metadata(seeded.join("link"))
            .unwrap()
            .is_symlink());
        // Writing in the copy leaves the base untouched, and the files are not hard links.
        fs::write(seeded.join("dep/index.js"), "changed").unwrap();
        assert_eq!(
            fs::read_to_string(base.join("node_modules/dep/index.js")).unwrap(),
            "one"
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(base.join("node_modules/dep/index.js"))
                .unwrap()
                .nlink(),
            1
        );
        assert_ne!(
            fs::metadata(base.join("node_modules")).unwrap().ino(),
            fs::metadata(&seeded).unwrap().ino()
        );
        // An existing directory is left alone; a different lockfile seeds nothing.
        assert_eq!(seed(&base, &copy, &found).0[0].1, "present");
        let other = d.0.join("other");
        touch(&other.join("package.json"), "{}");
        touch(&other.join("package-lock.json"), "lock-2");
        assert_eq!(seed(&base, &other, &found).0[0].1, "lockfile_differs");
        assert!(absent(&other.join("node_modules")));
        // Seeding into the base itself does nothing.
        assert!(seed(&base, &base, &found).0.is_empty());
        // No leftover temporary names.
        assert!(fs::read_dir(&copy)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains("seeding")));
    }

    #[test]
    fn a_target_is_seeded_only_when_idle_and_never_replaced() {
        let d = Dir::new("rust");
        let (base, copy) = (d.0.join("base"), d.0.join("copy"));
        for root in [&base, &copy] {
            touch(&root.join("Cargo.toml"), "");
        }
        touch(&base.join("target/CACHEDIR.TAG"), "tag");
        touch(&base.join("target/debug/deps/a.rlib"), "a");
        let found = detect(&base);
        // No recorded compiler information: the base output is not trusted.
        assert_eq!(seed(&base, &copy, &found).0[0].1, "other_toolchain");
        assert!(absent(&copy.join("target")));
        let rustc = Command::new("rustc").arg("-vV").output();
        let Ok(rustc) = rustc else { return };
        let text = String::from_utf8_lossy(&rustc.stdout).into_owned();
        let hash = text
            .lines()
            .find_map(|l| l.strip_prefix("commit-hash: "))
            .unwrap_or("none");
        touch(&base.join("target/.rustc_info.json"), hash);
        // A running build holds the lock: nothing is copied.
        use std::os::fd::AsRawFd;
        let lock = fs::File::create(base.join("target/debug/.cargo-lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(seed(&base, &copy, &found).0[0].1, "base_build_running");
        drop(lock);
        let outcome = seed(&base, &copy, &found).0[0].1;
        assert!(matches!(outcome, "cloned" | "copied"), "{outcome}");
        fs::write(copy.join("target/debug/deps/a.rlib"), "changed").unwrap();
        assert_eq!(
            fs::read_to_string(base.join("target/debug/deps/a.rlib")).unwrap(),
            "a"
        );
        assert_eq!(seed(&base, &copy, &found).0[0].1, "present");
    }

    #[test]
    fn the_cache_lives_below_the_project_tmp_and_is_bounded() {
        let d = Dir::new("cache");
        assert_eq!(cache_root(&d.0), d.0.join(".tmp/cache"));
        let found = Detected {
            python: true,
            ..Default::default()
        };
        let env = environment(&d.0, None, &found, &none);
        prepare_directories(&env, &d.0).unwrap();
        let pip = cache_root(&d.0).join("pip");
        for (i, size) in [40usize, 40, 40].into_iter().enumerate() {
            fs::write(pip.join(format!("f{i}")), vec![0u8; size]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(prune(&d.0, 200), 0);
        assert_eq!(prune(&d.0, 90), 40);
        assert!(!pip.join("f0").exists() && pip.join("f2").exists());
        let summary = summary(&d.0, None, None, &none);
        assert_eq!(summary["toolchains"], json!([]));
    }
}

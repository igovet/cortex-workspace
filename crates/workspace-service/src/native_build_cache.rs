//! Build-cache environment for commands run in an isolated assignment copy; the
//! detection, seeding and variable rules are in `cortex_core::build_cache`.

use std::ffi::OsString;
use std::path::Path;

use cortex_core::build_cache;

fn lookup(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(Into::into)
        .filter(|p: &std::path::PathBuf| p.is_absolute())
}

/// Seed `copy` once from `base` and return the variables for its commands. A command in
/// the base checkout itself gets nothing. Never fails: a gap leaves an ordinary build.
pub(crate) fn prepare(base: &Path, copy: &Path) -> Vec<(String, OsString)> {
    if base == copy {
        return Vec::new();
    }
    let detected = build_cache::detect(copy);
    if detected.is_empty() {
        return Vec::new();
    }
    let env = build_cache::environment(base, home().as_deref(), &detected, &lookup);
    let _ = build_cache::prepare_directories(&env, base);
    // One attempt per copy: a completed attempt leaves a marker below the cache root.
    let marker = build_cache::cache_root(base)
        .join("seeded")
        .join(copy_name(copy));
    if !marker.exists() && std::fs::create_dir_all(marker.parent().unwrap_or(base)).is_ok() {
        let report = build_cache::seed(base, copy, &detected);
        if report
            .0
            .iter()
            .all(|(_, o)| !matches!(*o, "base_build_running" | "failed"))
        {
            let _ = std::fs::write(&marker, format!("{report:?}"));
        }
        build_cache::prune(base, build_cache::CACHE_CAP_BYTES);
    }
    env
}

/// The persistent Cargo target of the early checks of one copy: a directory of its own
/// below the project's cache root (never the worker's `target`, so the two never
/// contend for Cargo's lock). The first call seeds it from the base checkout's idle
/// target under the rules of worker seeding; later calls reuse it. `None` when it
/// cannot be created. Blocking.
pub(crate) fn early_target(base: &Path, copy: &Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let parent = build_cache::cache_root(base).join("early-target");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&parent)
        .ok()?;
    let target = parent.join(copy_name(copy));
    if !target.exists() {
        if base != copy {
            if let Some(relative) = build_cache::detect(copy).rust.first() {
                let _ = build_cache::seed_target(&base.join(relative).join("target"), &target);
            }
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&target)
            .ok()?;
    }
    Some(target)
}

/// Keep the project's cache (early-check targets included) within its bound.
pub(crate) fn bound(base: &Path) -> u64 {
    build_cache::prune(base, build_cache::CACHE_CAP_BYTES)
}

/// The capsule fact: which caches are configured for the project's copies.
pub(crate) fn fact(project: &Path) -> serde_json::Value {
    build_cache::summary(project, None, home().as_deref(), &lookup)
}

fn copy_name(copy: &Path) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    copy.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_checkout_itself_gets_no_cache_environment() {
        let dir = std::env::temp_dir().join(format!("bc-svc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        assert!(prepare(&dir, &dir).is_empty());
        // The early-check target persists between calls, is private to the copy, and
        // lies below the cache that eviction bounds.
        let copy = dir.join("copy");
        let first = early_target(&dir, &copy).unwrap();
        std::fs::write(first.join("artifact"), "x").unwrap();
        let second = early_target(&dir, &copy).unwrap();
        assert_eq!(first, second);
        assert!(second.join("artifact").exists());
        assert!(first.starts_with(build_cache::cache_root(&dir)));
        assert_ne!(first, early_target(&dir, &dir.join("other")).unwrap());
        assert_ne!(first, dir.join("target"));
        // Eviction removes old early-check files once the cache exceeds its bound.
        std::fs::write(first.join("big"), vec![0u8; 4096]).unwrap();
        assert!(build_cache::prune(&dir, 100) > 0);
        assert!(first.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

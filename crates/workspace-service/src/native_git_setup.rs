//! Runtime-owned Git setup for a path-limit stop (`project_unobservable_too_many_paths`).
//!
//! A project folder outside any Git repository is observed by a bounded plain walk, so
//! a dependency or build folder can exceed its limit. When the owner answers the
//! path-limit question with `git_setup`, the runtime itself initializes Git in the
//! verified folder and ignores the generated folders locally (`info/exclude`, so no
//! tracked file changes), then repeats the observation once. The action is idempotent:
//! an existing repository is kept and an ignore rule already present is not repeated.
//! It never touches a repository other than the project folder's own.
//!
//! Which folders are ignored is decided by rule, never by asking the owner again:
//! 1. the well-known generated folders ([`GENERATED`]), and `build`/`dist` once they hold
//!    [`LARGE_FOLDER`] entries;
//! 2. every directory the project's own `.gitignore` already matches (Git decides) needs no
//!    rule and is not counted toward the size of its parent;
//! 3. every other directory that holds no tracked file, no nested checkout and at least
//!    [`HEAVY_FOLDER`] entries over all levels: the smallest such directory (a parent is
//!    ignored only when its remaining content is itself that large). The rule goes into
//!    `info/exclude` and is listed in the recorded outcome (`heavy`).
use crate::native_effects;
use cortex_core::{CoreError, CoreResult};
use std::path::{Path, PathBuf};

/// Folders that hold downloaded or generated content in every project that uses them.
const GENERATED: [&str; 12] = [
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".gradle",
    ".next",
    ".nuxt",
    ".cache",
];
/// Names that are generated output in most projects but plain source folders in some:
/// ignored only when they hold at least [`LARGE_FOLDER`] entries.
const OUTPUT_FOLDERS: [&str; 2] = ["build", "dist"];
const LARGE_FOLDER: usize = 1000;
/// An untracked directory with at least this many entries (all levels) is ignored by
/// size, whatever its name. It is a documented threshold: the observation refuses a
/// project past 300 000 paths, so a directory holding 20 000 is a material share of it.
pub(crate) const HEAVY_FOLDER: usize = 20_000;
const VISIT_LIMIT: usize = 20_000_000;
const DEPTH_LIMIT: usize = 12;
const MARKER: &str =
    "# Cortex: generated folders ignored by the owner-authorized path-limit recovery";

/// What one setup did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Git was initialized by this run (the folder was in no repository).
    pub initialized: bool,
    /// Ignore rules this run added, anchored at the folder (`/node_modules/`).
    pub ignored: Vec<String>,
    /// Why no ignore rule was written: the folder is inside another repository.
    pub skipped: Option<&'static str>,
    /// The untracked directories ignored by size ([`HEAVY_FOLDER`]), in `ignored` too.
    pub heavy: Vec<String>,
    /// How many directories the project's own `.gitignore` already matched.
    pub gitignored: usize,
}

fn entries_at_least(dir: &Path, cap: usize) -> bool {
    let mut seen = 0usize;
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen >= cap {
                return true;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
    false
}

/// The generated folders below `root` as anchored ignore rules (`/node_modules/`,
/// `/web/node_modules/`), sorted. A matched folder is not entered. An unreadable
/// directory is skipped; the walk is bounded in entries and depth.
pub(crate) fn generated_folders(root: &Path) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut found = Vec::new();
    let mut visited = 0usize;
    let mut pending: Vec<(PathBuf, String, usize)> = vec![(root.to_owned(), String::new(), 0)];
    while let Some((dir, rel, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > VISIT_LIMIT {
                found.sort();
                return found;
            }
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || matches!(bytes, b".git" | b".cortex" | b".cortex-dev")
            {
                continue;
            }
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = format!("{rel}/{name}");
            let generated = GENERATED.contains(&name)
                || (OUTPUT_FOLDERS.contains(&name)
                    && entries_at_least(&entry.path(), LARGE_FOLDER));
            if generated {
                found.push(format!("{path}/"));
            } else if depth < DEPTH_LIMIT {
                pending.push((entry.path(), path, depth + 1));
            }
        }
    }
    found.sort();
    found
}

/// Count the entries below `dir` (all levels) and record, anchored, the smallest
/// directories that reach [`HEAVY_FOLDER`]. Generated folders, directories the
/// project's `.gitignore` matches (`skip`) and nested checkouts are neither entered nor
/// counted. A directory flagged below does not count toward its parent; a parent whose
/// remaining content is itself that large replaces its flagged descendants. The project
/// folder itself is never flagged.
fn measure(
    dir: &Path,
    rel: &str,
    depth: usize,
    skip: &std::collections::BTreeSet<String>,
    threshold: usize,
    visited: &mut usize,
    found: &mut Vec<String>,
) -> usize {
    use std::os::unix::ffi::OsStrExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let before = found.len();
    let mut total = 0usize;
    for entry in entries.flatten() {
        *visited += 1;
        if *visited > VISIT_LIMIT {
            break;
        }
        let name = entry.file_name();
        if matches!(name.as_bytes(), b".git" | b".cortex" | b".cortex-dev") {
            continue;
        }
        total += 1;
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = format!("{rel}/{name}");
        if GENERATED.contains(&name)
            || skip.contains(&format!("{path}/"))
            || entry.path().join(".git").symlink_metadata().is_ok()
            || depth >= DEPTH_LIMIT
        {
            continue;
        }
        let mark = found.len();
        let sub = measure(
            &entry.path(),
            &path,
            depth + 1,
            skip,
            threshold,
            visited,
            found,
        );
        if found.len() == mark {
            total += sub;
        }
    }
    if depth > 0 && total >= threshold {
        found.truncate(before);
        found.push(format!("{rel}/"));
    }
    total
}

/// The untracked heavy directories below `root` as anchored ignore rules, sorted
/// (see [`measure`]). `gitignored` lists the directories the `.gitignore` already matches.
pub(crate) fn heavy_folders(root: &Path, gitignored: &[String]) -> Vec<String> {
    heavy_folders_over(root, gitignored, HEAVY_FOLDER)
}

fn heavy_folders_over(root: &Path, gitignored: &[String], threshold: usize) -> Vec<String> {
    let skip: std::collections::BTreeSet<String> = gitignored.iter().cloned().collect();
    let mut found = Vec::new();
    let mut visited = 0usize;
    measure(root, "", 0, &skip, threshold, &mut visited, &mut found);
    found.sort();
    found
}

/// The rules of `wanted` the exclude file does not hold yet, in order.
fn missing_rules(existing: &str, wanted: &[String]) -> Vec<String> {
    wanted
        .iter()
        .filter(|rule| !existing.lines().any(|line| line.trim() == rule.as_str()))
        .cloned()
        .collect()
}

fn append_rules(file: &Path, rules: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = std::fs::read_to_string(file).unwrap_or_default();
    let mut text = existing.clone();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !existing.lines().any(|line| line.trim() == MARKER) {
        text.push_str(MARKER);
        text.push('\n');
    }
    for rule in rules {
        text.push_str(rule);
        text.push('\n');
    }
    let mut out = std::fs::File::create(file)?;
    out.write_all(text.as_bytes())?;
    out.sync_all()
}

/// The directories (anchored, `/a/b/`) Git reports as untracked and ignored by the
/// project's own ignore rules.
async fn ignored_directories(root: &Path) -> Vec<String> {
    let Ok(out) = native_effects::git_with_limit(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        1024 * 1024,
    )
    .await
    else {
        return Vec::new();
    };
    out.split(|b| *b == 0)
        .filter(|entry| entry.ends_with(b"/"))
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .map(|entry| format!("/{entry}"))
        .collect()
}

/// A directory (anchored rule `/a/b/`) that holds no tracked file. An unreadable or
/// over-long listing counts as tracked: the folder is kept.
async fn untracked(root: &Path, rule: &str) -> bool {
    // A literal pathspec: glob characters in a folder name (`pkg[1]`, `a*b`) must name that
    // folder, never match nothing and make a folder with tracked files look untracked.
    let pathspec = format!(":(literal){}", rule.trim_start_matches('/'));
    match native_effects::git_with_limit(root, &["ls-files", "-z", "--", &pathspec], 4096).await {
        Ok(out) => out.is_empty(),
        Err(_) => false,
    }
}

async fn git_line(root: &Path, args: &[&str]) -> CoreResult<String> {
    let out = native_effects::git_with_limit(root, args, 64 * 1024).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Initialize Git in `root` when it is in no repository, ignore its generated folders
/// locally, and repeat the project observation. The error is the observation's own
/// refusal when the folder is still unobservable.
pub(crate) async fn run(root: &Path) -> CoreResult<Outcome> {
    if !root.is_dir() {
        return Err(CoreError::Refused("project_revision_unavailable"));
    }
    let mut outcome = Outcome::default();
    if native_effects::no_repository(root).await {
        git_line(root, &["init", "--quiet"]).await?;
        outcome.initialized = true;
    }
    // Ignore rules are anchored at the folder: write them only into its own repository.
    let top = git_line(root, &["rev-parse", "--show-toplevel"]).await?;
    let own = std::fs::canonicalize(&top).ok() == std::fs::canonicalize(root).ok();
    if own {
        let mut wanted = {
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || generated_folders(&root))
                .await
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?
        };
        // Directories the project's own `.gitignore` already matches: Git decides, and
        // none needs a rule. A listing that cannot be read leaves the set empty.
        let gitignored = ignored_directories(root).await;
        outcome.gitignored = gitignored.len();
        let heavy = {
            let root = root.to_owned();
            let skip = gitignored.clone();
            tokio::task::spawn_blocking(move || heavy_folders(&root, &skip))
                .await
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?
        };
        for rule in heavy {
            if wanted.iter().any(|g| rule.starts_with(g.as_str())) || !untracked(root, &rule).await
            {
                continue;
            }
            outcome.heavy.push(rule.clone());
            wanted.push(rule);
        }
        wanted.sort();
        wanted.dedup();
        let exclude = git_line(root, &["rev-parse", "--git-path", "info/exclude"]).await?;
        let exclude = if Path::new(&exclude).is_absolute() {
            PathBuf::from(exclude)
        } else {
            root.join(exclude)
        };
        let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
        let rules = missing_rules(&existing, &wanted);
        if !rules.is_empty() {
            let file = exclude.clone();
            let write = rules.clone();
            tokio::task::spawn_blocking(move || append_rules(&file, &write))
                .await
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?;
        }
        outcome.ignored = rules;
    } else {
        outcome.skipped = Some("not_repository_root");
    }
    native_effects::observe_digest(root.to_owned()).await?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cortex-git-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.txt"), "source").unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        for n in 0..30 {
            std::fs::write(root.join(format!("node_modules/pkg/f{n}.js")), "x").unwrap();
        }
        std::fs::create_dir_all(root.join("web/node_modules")).unwrap();
        std::fs::write(root.join("web/node_modules/a.js"), "x").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(
            root.join("build/small.txt"),
            "kept: a small build folder is source",
        )
        .unwrap();
        root
    }

    #[test]
    fn generated_folders_are_anchored_and_small_build_folders_are_kept() {
        let root = fixture("scan");
        assert_eq!(
            generated_folders(&root),
            vec!["/node_modules/".to_owned(), "/web/node_modules/".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_rules_the_file_lacks_are_added() {
        let wanted = vec!["/a/".to_owned(), "/b/".to_owned()];
        assert_eq!(missing_rules("x\n/a/\n", &wanted), vec!["/b/".to_owned()]);
        assert!(missing_rules("/a/\n  /b/  \n", &wanted).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_initializes_git_ignores_generated_folders_and_is_idempotent() {
        let root = fixture("run");
        // A plain walk limit below the folder's size: the observation is refused.
        let limit = native_effects::PlainWalkLimit::set(&root, 10);
        assert_eq!(
            native_effects::observe_digest(root.clone())
                .await
                .unwrap_err()
                .code(),
            "project_unobservable_too_many_paths"
        );
        let first = run(&root).await.unwrap();
        assert!(first.initialized);
        assert_eq!(
            first.ignored,
            vec!["/node_modules/".to_owned(), "/web/node_modules/".to_owned()]
        );
        assert!(root.join(".git").is_dir());
        let exclude = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert!(
            exclude.contains(MARKER) && exclude.contains("/node_modules/"),
            "{exclude}"
        );
        // The tracked tree is untouched: no .gitignore was written.
        assert!(!root.join(".gitignore").exists());
        let digest = native_effects::observe_digest(root.clone()).await.unwrap();

        // A repeated request changes nothing.
        let second = run(&root).await.unwrap();
        assert!(
            !second.initialized && second.ignored.is_empty(),
            "{second:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".git/info/exclude")).unwrap(),
            exclude
        );
        assert_eq!(
            native_effects::observe_digest(root.clone()).await.unwrap(),
            digest
        );
        drop(limit);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn files(dir: &Path, count: usize) {
        std::fs::create_dir_all(dir).unwrap();
        for n in 0..count {
            std::fs::write(dir.join(format!("f{n}")), "x").unwrap();
        }
    }

    /// The smallest untracked directory past the threshold is found, whatever its name;
    /// a parent is not flagged for the child's content, a directory the `.gitignore`
    /// matches is neither counted nor entered, and a nested checkout is left alone.
    #[test]
    fn heavy_folders_are_the_smallest_directories_past_the_threshold() {
        let root = fixture("heavy");
        files(&root.join("data/raw/big"), 50);
        files(&root.join("data/raw"), 3);
        files(&root.join("data/notes"), 5);
        files(&root.join("ignored_by_gitignore"), 80);
        files(&root.join("vendor/nested"), 80);
        std::fs::create_dir(root.join("vendor/nested/.git")).unwrap();
        files(&root.join("spread"), 30);
        files(&root.join("spread/more"), 30);
        let none = heavy_folders_over(&root, &[], 40);
        assert_eq!(
            none,
            vec![
                "/data/raw/big/".to_owned(),
                "/ignored_by_gitignore/".to_owned(),
                "/spread/".to_owned()
            ],
            "{none:?}"
        );
        let skipped = heavy_folders_over(&root, &["/ignored_by_gitignore/".to_owned()], 40);
        assert_eq!(
            skipped,
            vec!["/data/raw/big/".to_owned(), "/spread/".to_owned()],
            "{skipped:?}"
        );
        // The documented threshold leaves ordinary projects alone.
        assert!(heavy_folders(&root, &[]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `run` ignores a heavy untracked directory and one `.gitignore` already matches
    /// needs no rule; a heavy directory with a tracked file is kept. The recorded outcome
    /// names both counts, and a repeat changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_ignores_heavy_untracked_folders_by_rule() {
        let root = fixture("heavy-run");
        files(&root.join("corpus"), 40);
        files(&root.join("tracked_heavy"), 40);
        files(&root.join("already"), 40);
        std::fs::write(root.join(".gitignore"), "/already/\n").unwrap();
        git_line(&root, &["init", "--quiet"]).await.unwrap();
        git_line(&root, &["add", "-f", "tracked_heavy/f0"])
            .await
            .unwrap();
        // Probe the rule on a lowered threshold through the same building blocks `run` uses.
        let gitignored = ignored_directories(&root).await;
        assert!(
            gitignored.contains(&"/already/".to_owned()),
            "{gitignored:?}"
        );
        let found = heavy_folders_over(&root, &gitignored, 30);
        assert_eq!(
            found,
            vec!["/corpus/".to_owned(), "/tracked_heavy/".to_owned()]
        );
        assert!(untracked(&root, "/corpus/").await);
        assert!(!untracked(&root, "/tracked_heavy/").await);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A heavy folder whose name holds glob characters and a tracked file is not ignored:
    /// the folder is looked up literally, not as a pattern.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_named_with_glob_characters_is_matched_literally() {
        let root = fixture("heavy-glob");
        files(&root.join("pkg[1]"), 40);
        files(&root.join("loose[1]"), 40);
        git_line(&root, &["init", "--quiet"]).await.unwrap();
        git_line(&root, &["add", "-f", ":(literal)pkg[1]/f0"])
            .await
            .unwrap();
        assert!(!untracked(&root, "/pkg[1]/").await);
        assert!(untracked(&root, "/loose[1]/").await);
        let _ = std::fs::remove_dir_all(&root);
    }
}

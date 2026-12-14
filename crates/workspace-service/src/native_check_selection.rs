//! Related-check selection for node work and intermediate verification.
//!
//! The final verification of a task always runs the complete required suite once.
//! Before that, only the checks related to the files that changed run. A check is
//! related to a changed file when, in this order of evidence:
//!
//! 1. the check names the file, or a directory holding it, as an argument
//!    (paths and scopes the plan declares);
//! 2. a `cargo ... -p <crate>` check names the crate that owns the file or a crate
//!    that depends on it by `path` (a check without `-p` covers every crate);
//! 3. an `npm`/`pnpm`/`yarn`/`npx`/`vitest`/`tsc` check runs in the package
//!    directory (`--prefix`, `-C`, `--cwd`, or the checkout root) that holds the file;
//! 4. the check names a test file adjacent to the changed source (same stem,
//!    `.test`/`.spec`/`_test`/`test_` ignored).
//!
//! A check whose argv matches none of these shapes is unknown and always selected.
//! A changed file that no check covers falls back to the full set. Without a
//! changed-file list the full set is selected. Every unselected check is reported
//! as not run (`unrelated_to_changes`), never as passed. When every changed file is
//! documentation (`.md`, `docs/`), only a check that names a changed file or its
//! directory is selected; the others are not run with `docs_only`.
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

/// Which verification the selection serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Node work or intermediate verification: related checks only.
    Intermediate,
    /// The one final run: the complete required suite.
    Final,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) index: usize,
    pub(crate) argv: Vec<String>,
    pub(crate) reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) selected: Vec<Entry>,
    /// Checks that did not run, with `unrelated_to_changes`; never counted as passed.
    pub(crate) not_run: Vec<Entry>,
    /// Why every check was selected, when that is the whole selection.
    pub(crate) full_reason: Option<String>,
}

impl Selection {
    pub(crate) fn to_json(&self) -> Value {
        let list = |entries: &[Entry]| {
            entries
                .iter()
                .map(|e| json!({"index":e.index,"argv":e.argv,"reason":e.reason}))
                .collect::<Vec<_>>()
        };
        json!({"selected":list(&self.selected),"not_run":list(&self.not_run),
            "full":self.full_reason.is_some(),"full_reason":self.full_reason})
    }
}

fn full(checks: &[Vec<String>], reason: &str) -> Selection {
    Selection {
        selected: checks
            .iter()
            .enumerate()
            .map(|(index, argv)| Entry {
                index,
                argv: argv.clone(),
                reason: reason.to_owned(),
            })
            .collect(),
        not_run: Vec::new(),
        full_reason: Some(reason.to_owned()),
    }
}

/// Select the checks to run. `changed` is `None` when the changed files are not
/// known (then the full set is selected).
pub(crate) fn select(
    phase: Phase,
    root: &Path,
    changed: Option<&[String]>,
    checks: &[Vec<String>],
) -> Selection {
    if phase == Phase::Final {
        return full(checks, "final_full_required");
    }
    let Some(changed) = changed.filter(|c| !c.is_empty()) else {
        return full(checks, "changed_files_unknown");
    };
    let files: Vec<String> = changed.iter().filter_map(|f| relative(root, f)).collect();
    if files.len() != changed.len() {
        return full(checks, "changed_file_outside_checkout");
    }
    if files.iter().all(|f| is_doc(f)) {
        // Documentation only: no code check can be affected. A check that names a
        // changed file or its directory still runs; every other one is not run.
        let mut selection = Selection {
            selected: Vec::new(),
            not_run: Vec::new(),
            full_reason: None,
        };
        for (index, argv) in checks.iter().enumerate() {
            let named: BTreeSet<String> = files
                .iter()
                .filter(|f| paths_in(root, argv).iter().any(|p| under(f, p)))
                .map(|f| format!("declared_path:{f}"))
                .collect();
            if named.is_empty() {
                selection.not_run.push(Entry {
                    index,
                    argv: argv.clone(),
                    reason: "docs_only".to_owned(),
                });
            } else {
                selection.selected.push(Entry {
                    index,
                    argv: argv.clone(),
                    reason: named.into_iter().take(4).collect::<Vec<_>>().join(","),
                });
            }
        }
        return selection;
    }
    let crates = Crates::scan(root);
    let kinds: Vec<Kind> = checks.iter().map(|argv| classify(root, argv)).collect();
    let mut reasons: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (index, kind) in kinds.iter().enumerate() {
        if matches!(kind, Kind::Unknown) {
            reasons
                .entry(index)
                .or_default()
                .insert("mapping_unknown".to_owned());
        }
    }
    for file in &files {
        let mut covered = false;
        for (index, kind) in kinds.iter().enumerate() {
            if let Some(reason) = covers(root, &crates, kind, &checks[index], file) {
                covered = true;
                reasons
                    .entry(index)
                    .or_default()
                    .insert(format!("{reason}:{file}"));
            }
        }
        if !covered {
            return full(checks, &format!("changed_file_unmapped:{file}"));
        }
    }
    let mut selection = Selection {
        selected: Vec::new(),
        not_run: Vec::new(),
        full_reason: None,
    };
    for (index, argv) in checks.iter().enumerate() {
        match reasons.get(&index) {
            Some(why) => selection.selected.push(Entry {
                index,
                argv: argv.clone(),
                reason: why.iter().take(4).cloned().collect::<Vec<_>>().join(","),
            }),
            None => selection.not_run.push(Entry {
                index,
                argv: argv.clone(),
                reason: "unrelated_to_changes".to_owned(),
            }),
        }
    }
    selection
}

/// Markdown or a file below `docs/`.
fn is_doc(file: &str) -> bool {
    file.starts_with("docs/") || file.ends_with(".md")
}

fn relative(root: &Path, file: &str) -> Option<String> {
    let path = Path::new(file);
    let path = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

enum Kind {
    Cargo {
        packages: Vec<String>,
    },
    Node {
        dir: Option<String>,
    },
    /// Paths named in the argv are the only evidence.
    Paths,
    Unknown,
}

fn program(argv: &[String]) -> &str {
    argv.first()
        .map(|p| p.rsplit('/').next().unwrap_or(p))
        .unwrap_or("")
}

fn classify(root: &Path, argv: &[String]) -> Kind {
    let name = program(argv);
    if name == "cargo" || name == "cargo.exe" {
        let mut packages = Vec::new();
        let mut words = argv.iter().skip(1);
        while let Some(word) = words.next() {
            if word == "--" {
                break;
            }
            if word == "-p" || word == "--package" {
                if let Some(p) = words.next() {
                    packages.push(p.clone());
                }
            } else if let Some(p) = word.strip_prefix("--package=") {
                packages.push(p.to_owned());
            }
        }
        return Kind::Cargo { packages };
    }
    if matches!(
        name,
        "npm" | "pnpm" | "yarn" | "npx" | "node" | "vitest" | "tsc" | "jest" | "eslint" | "bun"
    ) {
        let mut dir = None;
        let mut words = argv.iter().skip(1);
        while let Some(word) = words.next() {
            let value = match word.as_str() {
                "--prefix" | "-C" | "--cwd" | "--dir" => words.next().cloned(),
                other => other
                    .strip_prefix("--prefix=")
                    .or_else(|| other.strip_prefix("--cwd="))
                    .map(str::to_owned),
            };
            if let Some(value) = value {
                dir = relative(root, &value).or(Some(String::new()));
            }
        }
        return Kind::Node { dir };
    }
    if paths_in(root, argv).is_empty() {
        Kind::Unknown
    } else {
        Kind::Paths
    }
}

/// Relative path arguments that exist in the checkout or look like file paths.
fn paths_in(root: &Path, argv: &[String]) -> Vec<String> {
    argv.iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .filter_map(|a| {
            let a = a.split('=').next_back().unwrap_or(a);
            let rel = relative(root, a)?;
            (root.join(&rel).exists() || rel.contains('/')).then_some(rel)
        })
        .collect()
}

fn stem(file: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    let base = base.split('.').next().unwrap_or(base);
    base.trim_start_matches("test_")
        .trim_end_matches("_test")
        .to_owned()
}

fn is_test_name(file: &str) -> bool {
    let base = file.rsplit('/').next().unwrap_or(file);
    base.contains(".test.")
        || base.contains(".spec.")
        || base.contains("_test.")
        || base.starts_with("test_")
}

fn node_file(file: &str) -> bool {
    let base = file.rsplit('/').next().unwrap_or(file);
    matches!(
        base,
        "package.json" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "tsconfig.json"
    ) || file.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "ts" | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "json"
                | "css"
                | "scss"
                | "vue"
                | "svelte"
        )
    })
}

fn under(file: &str, dir: &str) -> bool {
    dir.is_empty() || file == dir || file.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

fn covers(
    root: &Path,
    crates: &Crates,
    kind: &Kind,
    argv: &[String],
    file: &str,
) -> Option<&'static str> {
    // 1. A declared path or scope.
    for path in paths_in(root, argv) {
        if under(file, &path) {
            return Some("declared_path");
        }
    }
    // 4. Adjacent test file naming the same source.
    if !is_test_name(file) {
        for path in paths_in(root, argv) {
            if is_test_name(&path) && stem(&path) == stem(file) {
                return Some("adjacent_test");
            }
        }
    }
    match kind {
        Kind::Cargo { packages } => {
            let rust = crates.owner(file).is_some()
                || file.ends_with(".rs")
                || matches!(
                    file,
                    "Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml" | ".cargo/config.toml"
                );
            if !rust {
                return None;
            }
            if packages.is_empty() {
                return Some("cargo_workspace");
            }
            let owner = crates.owner(file)?;
            let affected = crates.dependents(&owner);
            packages
                .iter()
                .any(|p| affected.contains(p))
                .then_some("cargo_package")
        }
        Kind::Node { dir } => {
            let dir = dir.clone().unwrap_or_default();
            (under(file, &dir) && node_file(file)).then_some("node_package")
        }
        _ => None,
    }
}

/// The crates of a checkout: name, directory and `path` dependencies.
struct Crates {
    /// `(dir, name, path dependency dirs)`
    list: Vec<(String, String, Vec<String>)>,
}

impl Crates {
    fn scan(root: &Path) -> Self {
        let mut list = Vec::new();
        let mut stack = vec![(root.to_owned(), 0usize)];
        let mut seen = 0usize;
        while let Some((dir, depth)) = stack.pop() {
            seen += 1;
            if seen > 2000 {
                break;
            }
            if let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) {
                if let Some(name) = package_name(&text) {
                    let rel = relative(root, dir.to_str().unwrap_or("")).unwrap_or_default();
                    let deps = path_deps(&text)
                        .into_iter()
                        .filter_map(|p| normalize(&rel, &p))
                        .collect();
                    list.push((rel, name, deps));
                }
            }
            if depth >= 4 {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if matches!(name.as_ref(), "target" | "node_modules" | ".git" | ".tmp")
                    || name.starts_with('.')
                {
                    continue;
                }
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push((entry.path(), depth + 1));
                }
            }
        }
        Self { list }
    }

    /// The crate whose directory is the longest prefix of the file.
    fn owner(&self, file: &str) -> Option<String> {
        self.list
            .iter()
            .filter(|(dir, _, _)| !dir.is_empty() && under(file, dir))
            .max_by_key(|(dir, _, _)| dir.len())
            .or_else(|| self.list.iter().find(|(dir, _, _)| dir.is_empty()))
            .map(|(_, name, _)| name.clone())
    }

    /// The crate and every crate that depends on it through `path`, transitively.
    fn dependents(&self, name: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::from([name.to_owned()]);
        loop {
            let dirs: BTreeSet<&str> = self
                .list
                .iter()
                .filter(|(_, n, _)| out.contains(n))
                .map(|(d, _, _)| d.as_str())
                .collect();
            let before = out.len();
            for (_, n, deps) in &self.list {
                if deps.iter().any(|d| dirs.contains(d.as_str())) {
                    out.insert(n.clone());
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }
}

fn package_name(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some(rest) = line.strip_prefix("name") {
                let value = rest.trim_start().strip_prefix('=')?.trim();
                return Some(value.trim_matches('"').to_owned());
            }
        }
    }
    None
}

fn path_deps(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some(at) = rest.find("path") {
            let after = rest[at + 4..].trim_start();
            if let Some(value) = after.strip_prefix('=') {
                let value = value.trim_start();
                if let Some(value) = value.strip_prefix('"') {
                    if let Some(end) = value.find('"') {
                        out.push(value[..end].to_owned());
                    }
                }
            }
            rest = &rest[at + 4..];
        }
    }
    out
}

fn normalize(base: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// A cheap, runtime-derived check run in the background while a worker edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FastCheck {
    /// Identity of the unit (crate or package directory), for de-duplication.
    pub(crate) unit: String,
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: PathBuf,
}

/// Cheap checks for the units that hold the changed files: `cargo check -p <crate>`
/// for each affected crate, `npm --prefix <dir> run typecheck` for each package
/// whose `package.json` declares a `typecheck` script. Units without a known cheap
/// check yield nothing (the caller reports them as not run).
pub(crate) fn derive_fast(root: &Path, changed: &[String]) -> Vec<FastCheck> {
    let crates = Crates::scan(root);
    let mut out: BTreeMap<String, FastCheck> = BTreeMap::new();
    for file in changed.iter().filter_map(|f| relative(root, f)) {
        if let Some(name) = crates.owner(&file) {
            if file.ends_with(".rs")
                || file.ends_with("Cargo.toml")
                || file == "Cargo.lock"
                || file.ends_with("build.rs")
            {
                out.entry(format!("cargo:{name}"))
                    .or_insert_with(|| FastCheck {
                        unit: format!("cargo:{name}"),
                        argv: [
                            "cargo",
                            "check",
                            "--locked",
                            "--offline",
                            "-p",
                            name.as_str(),
                        ]
                        .map(String::from)
                        .to_vec(),
                        cwd: root.to_owned(),
                    });
            }
        }
        if node_file(&file) {
            if let Some(dir) = node_package(root, &file) {
                let manifest = root.join(&dir).join("package.json");
                let has = std::fs::read_to_string(manifest)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .is_some_and(|v| v["scripts"]["typecheck"].is_string());
                if has {
                    let prefix = if dir.is_empty() {
                        ".".to_owned()
                    } else {
                        dir.clone()
                    };
                    out.entry(format!("node:{dir}"))
                        .or_insert_with(|| FastCheck {
                            unit: format!("node:{dir}"),
                            argv: ["npm", "--prefix", prefix.as_str(), "run", "typecheck"]
                                .map(String::from)
                                .to_vec(),
                            cwd: root.to_owned(),
                        });
                }
            }
        }
    }
    out.into_values().collect()
}

/// The nearest directory at or above the file with a `package.json`.
fn node_package(root: &Path, file: &str) -> Option<String> {
    let mut dir = file
        .rsplit_once('/')
        .map(|(d, _)| d.to_owned())
        .unwrap_or_default();
    loop {
        if root.join(&dir).join("package.json").is_file() {
            return Some(dir);
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir
            .rsplit_once('/')
            .map(|(d, _)| d.to_owned())
            .unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "check-selection-{name}-{}",
            crate::native_effects::identity().unwrap()
        ));
        let w = |p: &str, t: &str| {
            let path = root.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, t).unwrap();
        };
        w(
            "Cargo.toml",
            "[workspace]\nmembers=[\"crates/a\",\"crates/b\"]\n",
        );
        w("crates/a/Cargo.toml", "[package]\nname = \"a\"\n");
        w("crates/a/src/lib.rs", "");
        w(
            "crates/b/Cargo.toml",
            "[package]\nname = \"b\"\n[dependencies]\na = { path = \"../a\" }\n",
        );
        w("crates/b/src/lib.rs", "");
        w(
            "web/package.json",
            "{\"scripts\":{\"typecheck\":\"tsc\",\"test\":\"vitest\"}}",
        );
        w("web/src/x.ts", "");
        w("web/test/x.test.ts", "");
        w("docs/a.md", "");
        root
    }
    fn argv(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }
    fn indexes(entries: &[Entry]) -> Vec<usize> {
        entries.iter().map(|e| e.index).collect()
    }
    const A: &[&str] = &["cargo", "test", "-p", "a", "--locked", "--offline"];
    const B: &[&str] = &["cargo", "test", "-p", "b"];
    const WEB: &[&str] = &["npm", "--prefix", "web", "run", "test"];

    #[test]
    fn rust_file_selects_its_crate_and_its_path_dependents_only() {
        let root = fixture("rust");
        let checks = vec![argv(A), argv(B), argv(WEB)];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["crates/a/src/lib.rs".into()]),
            &checks,
        );
        assert_eq!(indexes(&s.selected), vec![0, 1]);
        assert_eq!(indexes(&s.not_run), vec![2]);
        assert_eq!(s.not_run[0].reason, "unrelated_to_changes");
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["crates/b/src/lib.rs".into()]),
            &checks,
        );
        assert_eq!(indexes(&s.selected), vec![1]);
        assert!(s.full_reason.is_none());
    }

    #[test]
    fn node_file_selects_its_package_and_adjacent_tests() {
        let root = fixture("node");
        let tsc = argv(&["tsc", "-p", "web"]);
        let one = argv(&["vitest", "run", "web/test/x.test.ts"]);
        let checks = vec![argv(A), argv(WEB), one, tsc];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["web/src/x.ts".into()]),
            &checks,
        );
        assert_eq!(indexes(&s.selected), vec![1, 2, 3]);
        assert_eq!(indexes(&s.not_run), vec![0]);
    }

    #[test]
    fn unmapped_file_or_unknown_changes_fall_back_to_full() {
        let root = fixture("full");
        let checks = vec![argv(A), argv(WEB)];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["scripts/x.sh".into()]),
            &checks,
        );
        assert_eq!(
            s.full_reason.as_deref(),
            Some("changed_file_unmapped:scripts/x.sh")
        );
        assert_eq!(indexes(&s.selected), vec![0, 1]);
        assert!(s.not_run.is_empty());
        let s = select(Phase::Intermediate, &root, None, &checks);
        assert_eq!(s.full_reason.as_deref(), Some("changed_files_unknown"));
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["/elsewhere/x.rs".into()]),
            &checks,
        );
        assert_eq!(
            s.full_reason.as_deref(),
            Some("changed_file_outside_checkout")
        );
    }

    #[test]
    fn an_unknown_check_is_always_selected_and_the_final_run_is_full() {
        let root = fixture("unknown");
        let checks = vec![argv(A), argv(B), argv(&["make", "lint"])];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["crates/b/src/lib.rs".into()]),
            &checks,
        );
        // `a` is not affected by `b`; the unknown `make lint` still runs.
        assert_eq!(indexes(&s.selected), vec![1, 2]);
        assert_eq!(indexes(&s.not_run), vec![0]);
        assert_eq!(s.selected[1].reason, "mapping_unknown");
        let s = select(
            Phase::Final,
            &root,
            Some(&["crates/b/src/lib.rs".into()]),
            &checks,
        );
        assert_eq!(s.full_reason.as_deref(), Some("final_full_required"));
        assert_eq!(indexes(&s.selected), vec![0, 1, 2]);
        assert_eq!(s.to_json()["full"], true);
    }

    #[test]
    fn a_docs_only_change_selects_no_check_unless_one_names_it_and_final_stays_full() {
        let root = fixture("docs");
        let checks = vec![argv(A), argv(WEB), argv(&["make", "lint"])];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["docs/a.md".into(), "crates/a/README.md".into()]),
            &checks,
        );
        assert!(s.selected.is_empty() && s.full_reason.is_none());
        assert!(s.not_run.iter().all(|e| e.reason == "docs_only"));
        assert_eq!(s.not_run.len(), 3);
        let named = vec![argv(A), argv(&["bash", "scripts/x.sh", "docs"])];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["docs/a.md".into()]),
            &named,
        );
        assert_eq!(indexes(&s.selected), vec![1]);
        assert_eq!(s.not_run[0].reason, "docs_only");
        let s = select(Phase::Final, &root, Some(&["docs/a.md".into()]), &checks);
        assert_eq!(s.full_reason.as_deref(), Some("final_full_required"));
        assert_eq!(s.selected.len(), 3);
    }

    #[test]
    fn declared_paths_and_workspace_cargo_checks_cover_files() {
        let root = fixture("declared");
        let checks = vec![
            argv(&["bash", "scripts/x.sh", "docs"]),
            argv(&["cargo", "test", "--workspace"]),
        ];
        let s = select(
            Phase::Intermediate,
            &root,
            Some(&["docs/a.md".into()]),
            &checks,
        );
        assert_eq!(indexes(&s.selected), vec![0]);
        assert!(s.selected[0].reason.starts_with("declared_path"));
        assert_eq!(indexes(&s.not_run), vec![1]);
    }

    #[test]
    fn fast_checks_are_derived_per_unit_and_skip_units_without_one() {
        let root = fixture("fast");
        let fast = derive_fast(
            &root,
            &[
                "crates/a/src/lib.rs".into(),
                "crates/a/src/other.rs".into(),
                "web/src/x.ts".into(),
                "docs/a.md".into(),
            ],
        );
        let units: Vec<_> = fast.iter().map(|f| f.unit.as_str()).collect();
        assert_eq!(units, vec!["cargo:a", "node:web"]);
        assert_eq!(
            fast[1].argv,
            argv(&["npm", "--prefix", "web", "run", "typecheck"])
        );
        assert!(derive_fast(&root, &["docs/a.md".into()]).is_empty());
    }
}

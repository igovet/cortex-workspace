//! The project-local scratch directory every runtime-launched command, engine session and
//! runtime-owned helper works in, so orchestration never writes to the system `/tmp` or
//! `/var/tmp` (those can be memory-backed and are shared with every other program).
//!
//! For any project folder (a checkout or a linked worktree) [`ensure`]:
//! 1. creates `<project>/.tmp` with private permissions (`0700`) when it is missing, and
//!    refuses a link, a non-directory or a directory another user owns;
//! 2. makes `.tmp/` ignored by Git *locally*, in the repository's `info/exclude`, never in
//!    a tracked file (a project whose own `.gitignore` already ignores it needs nothing;
//!    a folder outside any repository needs no rule);
//! 3. excludes existing marker directories locally so confined Git need not read their
//!    internal ignore files, then returns the scratch path.
//!
//! [`variables`] names every temp-directory variable the runtime sets for the processes it
//! launches. [`scratch`] creates one private, randomly named directory below `.tmp` for a
//! single command or helper. [`anonymous_spool`] is an in-memory spool for tiny helper
//! outputs that must touch no path at all. The setup is idempotent and safe to call
//! concurrently.
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// The scratch directory's name, directly inside the project folder.
pub const DIRECTORY: &str = ".tmp";

/// The temp-directory variables the runtime points at the scratch of every command and
/// worker session it launches: the POSIX/Windows-style names common tools read, plus the
/// Go, SQLite, Docker, npm and Claude Code specific ones (`CLAUDE_CODE_TMPDIR` moves Claude
/// Code's own temporary files, which default to the system `/tmp`).
pub const VARIABLES: [&str; 9] = [
    "TMPDIR",
    "TMP",
    "TEMP",
    "TEMPDIR",
    "GOTMPDIR",
    "SQLITE_TMPDIR",
    "DOCKER_TMPDIR",
    "npm_config_tmp",
    "CLAUDE_CODE_TMPDIR",
];

/// The system-wide temp directories orchestration must never write to.
pub const SYSTEM_TEMP: [&str; 2] = ["/tmp", "/var/tmp"];

const MARKER: &str = "# Cortex: private scratch directory of the orchestration runtime";

/// What the local ignore step found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignored {
    /// The rule was added to the repository's `info/exclude` by this call.
    Added,
    /// An existing exclude or `.gitignore` rule already ignores the directory.
    Already,
    /// The folder is in no Git repository: there is nothing to ignore.
    NotRepository,
    /// The exclude file could not be read or written. The directory is still usable: the
    /// runtime's own project observation never counts a top-level `.tmp`.
    Unwritable,
}

fn refuse(reason: &'static str) -> io::Error {
    io::Error::other(reason)
}

/// Create (or verify) `<root>/.tmp` and ignore it locally. See the module documentation.
pub fn ensure(root: &Path) -> io::Result<PathBuf> {
    ensure_reporting(root).map(|(path, _)| path)
}

/// [`ensure`], also reporting what the local ignore step did.
pub fn ensure_reporting(root: &Path) -> io::Result<(PathBuf, Ignored)> {
    if !root.is_absolute() || !fs::metadata(root)?.is_dir() {
        return Err(refuse("project_tmp_root_invalid"));
    }
    let path = root.join(DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() {
        // A symlink, a regular file or anything else never serves as scratch.
        return Err(refuse("project_tmp_not_a_directory"));
    }
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(refuse("project_tmp_foreign_owner"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    }
    let ignored = ignore_locally(root);
    Ok((path, ignored))
}

/// One private directory (`0700`, a random name) below the project's scratch for a single
/// command or helper. The caller removes it when its work ends.
pub fn scratch(root: &Path, prefix: &str) -> io::Result<PathBuf> {
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(refuse("project_tmp_prefix_invalid"));
    }
    let tmp = ensure(root)?;
    for _ in 0..16 {
        let path = tmp.join(format!("{prefix}-{}", random_hex()?));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(refuse("project_tmp_scratch_unavailable"))
}

/// The variables to set, as `(name, value)` pairs, for a process whose scratch is `tmp`.
pub fn variables(tmp: &Path) -> Vec<(&'static str, OsString)> {
    VARIABLES
        .iter()
        .map(|name| (*name, tmp.as_os_str().to_owned()))
        .collect()
}

/// Whether `path` is the system `/tmp` or `/var/tmp` or inside one, after lexical
/// normalization (so `/tmp/../tmp/x` and `/var/tmp//x` count). A relative path never does.
pub fn is_system_temp(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut normal = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => normal.push(part),
            Component::ParentDir => {
                normal.pop();
            }
            _ => {}
        }
    }
    SYSTEM_TEMP.iter().any(|dir| normal.starts_with(dir))
}

/// The user-level scratch root of a directory that is itself a Cortex project (a home
/// directory holding `.cortex`), relative to that directory: `.cache/cortex-scratch`.
pub const CACHE_SCRATCH: [&str; 2] = [".cache", "cortex-scratch"];

/// Whether `path` continues below `ancestor` through a Cortex scratch root: the project's
/// `.tmp` (the first component below `ancestor`) or the user-level `.cache/cortex-scratch`
/// (the first two). The owner-storage guards that refuse a directory below any project marker
/// (`.git`, `.cortex`, `.cortex-dev`) ignore a marker at such an ancestor: a scratch root is
/// runtime-owned, private and not project content, and tests and verification run inside it.
/// A marker at any other ancestor, or at a directory nested inside the scratch, still refuses.
pub fn path_in_scratch_of(ancestor: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(ancestor) else {
        return false;
    };
    let mut parts = rest.components().map(|c| c.as_os_str());
    match parts.next() {
        Some(first) if first == DIRECTORY => true,
        Some(first) if first == CACHE_SCRATCH[0] => {
            parts.next().is_some_and(|s| s == CACHE_SCRATCH[1])
        }
        _ => false,
    }
}

/// An in-memory file (`memfd`) for a tiny helper output that must not touch any path,
/// for example a Git query a child writes to. It is closed on exec; a duplicate of its
/// descriptor handed to a child as stdout stays writable there.
pub fn anonymous_spool() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    let name = c"cortex-spool";
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 12];
    let mut filled = 0usize;
    while filled < bytes.len() {
        let read = unsafe {
            libc::getrandom(bytes[filled..].as_mut_ptr().cast(), bytes.len() - filled, 0)
        };
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        filled += read as usize;
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The nearest enclosing repository top (a directory holding a `.git` entry) of `root`.
fn repository_top(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_owned)
}

/// The `info/exclude` file of the repository whose top is `top`: for a linked worktree the
/// common repository's, as Git reads it. Read from Git's own files; nothing is executed.
fn exclude_file(top: &Path) -> Option<PathBuf> {
    let dot = top.join(".git");
    let meta = fs::symlink_metadata(&dot).ok()?;
    let git_dir = if meta.is_dir() {
        dot
    } else if meta.is_file() {
        let text = fs::read_to_string(&dot).ok()?;
        let pointer = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
        let pointer = PathBuf::from(pointer);
        if pointer.is_absolute() {
            pointer
        } else {
            top.join(pointer)
        }
    } else {
        return None;
    };
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let text = PathBuf::from(text.trim());
            if text.is_absolute() {
                text
            } else {
                git_dir.join(text)
            }
        }
        Err(_) => git_dir,
    };
    Some(common.join("info").join("exclude"))
}

/// An ignore-pattern for a literal path component text: glob characters, a leading `#` or
/// `!` and trailing spaces are escaped.
fn escape(component: &str) -> String {
    let mut out = String::new();
    for (index, c) in component.chars().enumerate() {
        match c {
            '\\' | '*' | '?' | '[' | ']' => {
                out.push('\\');
                out.push(c);
            }
            '#' | '!' if index == 0 => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

/// The anchored rule that ignores `<root>/.tmp` in the repository whose top is `top`.
fn rule(top: &Path, root: &Path) -> Option<String> {
    let relative = root.strip_prefix(top).ok()?;
    let mut text = String::from("/");
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        let part = part.to_str()?;
        if part.contains(['\n', '\r']) {
            return None;
        }
        text.push_str(&escape(part));
        text.push('/');
    }
    text.push_str(DIRECTORY);
    text.push('/');
    Some(text)
}

/// Whether a line of an ignore file already ignores the scratch directory.
fn ignores(text: &str, rule: &str, at_top: bool) -> bool {
    text.lines().map(str::trim).any(|line| {
        line == rule || (at_top && matches!(line, ".tmp" | ".tmp/" | "/.tmp" | "/.tmp/"))
    })
}

/// Ignore scratch and existing channel directories locally. Best effort: the
/// outcome says what happened; a failure never prevents using the directory.
pub fn ignore_locally(root: &Path) -> Ignored {
    let Some(top) = repository_top(root) else {
        return Ignored::NotRepository;
    };
    let Some(rule) = rule(&top, root) else {
        return Ignored::Unwritable;
    };
    let at_top = top == root;
    let tracked = fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    let scratch_ignored = at_top && ignores(&tracked, &rule, true);
    // A confined command cannot read the marker's own .gitignore. Skip the
    // directory at its parent, even when scratch was already excluded.
    let prefix = rule.trim_end_matches('/').trim_end_matches(DIRECTORY);
    let markers: Vec<_> = [".cortex", ".cortex-dev"]
        .into_iter()
        .filter(|name| {
            let dir = root.join(name);
            let ignore = dir.join(".gitignore");
            fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
                && fs::symlink_metadata(&ignore).is_ok_and(|m| m.is_file() && m.len() == 2)
                && fs::read(ignore).is_ok_and(|bytes| bytes == b"*\n")
        })
        .map(|name| format!("{prefix}{name}/"))
        .filter(|entry| !at_top || !tracked.lines().any(|line| line == entry.as_str()))
        .collect();
    if scratch_ignored && markers.is_empty() {
        return Ignored::Already;
    }
    let Some(file) = exclude_file(&top) else {
        return Ignored::Unwritable;
    };
    let existing = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => return Ignored::Unwritable,
    };
    let mut rules = Vec::new();
    if !scratch_ignored && !ignores(&existing, &rule, at_top) {
        rules.push(rule);
    }
    for entry in markers {
        if !existing.lines().any(|line| line == entry.as_str()) {
            rules.push(entry);
        }
    }
    if rules.is_empty() {
        return Ignored::Already;
    }
    let mut addition = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        addition.push('\n');
    }
    if !existing.lines().any(|line| line.trim() == MARKER) {
        addition.push_str(MARKER);
        addition.push('\n');
    }
    for entry in rules {
        addition.push_str(&entry);
        addition.push('\n');
    }
    let written = (|| -> io::Result<()> {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&file)?;
        out.write_all(addition.as_bytes())?;
        out.sync_all()
    })();
    match written {
        Ok(()) => Ignored::Added,
        Err(_) => Ignored::Unwritable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cortex-project-tmp-{name}-{}-{}",
                std::process::id(),
                random_hex().unwrap()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
        fn repository(&self) -> &Path {
            fs::create_dir_all(self.0.join(".git/info")).unwrap();
            &self.0
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_a_private_directory_and_is_idempotent() {
        let f = Fixture::new("create");
        let path = ensure(&f.0).unwrap();
        assert_eq!(path, f.0.join(".tmp"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // A repeated call changes nothing and keeps content.
        fs::write(path.join("kept"), "x").unwrap();
        assert_eq!(ensure(&f.0).unwrap(), path);
        assert!(path.join("kept").exists());
    }

    #[test]
    fn a_loose_existing_directory_is_tightened_to_private() {
        let f = Fixture::new("loose");
        fs::create_dir(f.0.join(".tmp")).unwrap();
        fs::set_permissions(f.0.join(".tmp"), fs::Permissions::from_mode(0o755)).unwrap();
        ensure(&f.0).unwrap();
        assert_eq!(
            fs::metadata(f.0.join(".tmp")).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn a_link_or_a_file_is_never_used_as_scratch() {
        let f = Fixture::new("unsafe");
        fs::write(f.0.join(".tmp"), "").unwrap();
        assert_eq!(
            ensure(&f.0).unwrap_err().to_string(),
            "project_tmp_not_a_directory"
        );
        fs::remove_file(f.0.join(".tmp")).unwrap();
        let elsewhere = Fixture::new("elsewhere");
        std::os::unix::fs::symlink(&elsewhere.0, f.0.join(".tmp")).unwrap();
        assert_eq!(
            ensure(&f.0).unwrap_err().to_string(),
            "project_tmp_not_a_directory"
        );
        assert!(ensure(Path::new("relative")).is_err());
        assert!(ensure(&f.0.join("missing")).is_err());
    }

    #[test]
    fn git_ignores_it_locally_without_touching_tracked_files() {
        let f = Fixture::new("ignore");
        let top = f.repository();
        let (_, first) = ensure_reporting(top).unwrap();
        assert_eq!(first, Ignored::Added);
        let exclude = fs::read_to_string(top.join(".git/info/exclude")).unwrap();
        assert!(
            exclude.contains(MARKER) && exclude.contains("\n/.tmp/\n"),
            "{exclude}"
        );
        assert!(!top.join(".gitignore").exists());
        // Idempotent: the same rule is never written twice.
        let (_, second) = ensure_reporting(top).unwrap();
        assert_eq!(second, Ignored::Already);
        assert_eq!(
            fs::read_to_string(top.join(".git/info/exclude")).unwrap(),
            exclude
        );
    }

    #[test]
    fn confined_git_skips_markers_even_when_scratch_is_already_ignored() {
        let f = Fixture::new("markers");
        let top = &f.0;
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(top)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            output.stdout
        };
        git(&["init", "-q"]);
        ensure(top).unwrap();
        for name in [".cortex", ".cortex-dev"] {
            let dir = top.join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("marker"), "").unwrap();
        }
        // A directory name alone must not hide any user files.
        assert_eq!(ensure_reporting(top).unwrap().1, Ignored::Already);
        for name in [".cortex", ".cortex-dev"] {
            fs::write(top.join(name).join(".gitignore"), "*\n").unwrap();
        }
        fs::write(top.join("README.md"), "visible").unwrap();
        assert_eq!(ensure_reporting(top).unwrap().1, Ignored::Added);
        assert_eq!(ensure_reporting(top).unwrap().1, Ignored::Already);
        // Git cannot rely on the inner file when running under confinement.
        for name in [".cortex", ".cortex-dev"] {
            fs::remove_file(top.join(name).join(".gitignore")).unwrap();
        }
        let status = git(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ]);
        assert_eq!(status, b"?? README.md\0");
    }

    #[test]
    fn an_existing_rule_or_gitignore_entry_is_respected() {
        let f = Fixture::new("existing");
        let top = f.repository();
        fs::write(top.join(".git/info/exclude"), "# mine\n.tmp/").unwrap();
        assert_eq!(ensure_reporting(top).unwrap().1, Ignored::Already);
        assert_eq!(
            fs::read_to_string(top.join(".git/info/exclude")).unwrap(),
            "# mine\n.tmp/"
        );
        let g = Fixture::new("gitignore");
        g.repository();
        fs::write(g.0.join(".gitignore"), "target/\n/.tmp/\n").unwrap();
        assert_eq!(ensure_reporting(&g.0).unwrap().1, Ignored::Already);
        assert!(!g.0.join(".git/info/exclude").exists());
        // An exclude file without a trailing newline keeps its last rule.
        let h = Fixture::new("newline");
        h.repository();
        fs::write(h.0.join(".git/info/exclude"), "node_modules/").unwrap();
        assert_eq!(ensure_reporting(&h.0).unwrap().1, Ignored::Added);
        let text = fs::read_to_string(h.0.join(".git/info/exclude")).unwrap();
        assert!(
            text.starts_with("node_modules/\n") && text.ends_with("/.tmp/\n"),
            "{text}"
        );
    }

    #[test]
    fn a_linked_worktree_writes_the_common_repositorys_exclude() {
        let f = Fixture::new("worktree");
        let common = f.0.join("main/.git");
        let admin = common.join("worktrees/wt");
        fs::create_dir_all(admin.clone()).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        let tree = f.0.join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert_eq!(ensure_reporting(&tree).unwrap().1, Ignored::Added);
        let exclude = fs::read_to_string(common.join("info/exclude")).unwrap();
        assert!(exclude.contains("/.tmp/"), "{exclude}");
    }

    #[test]
    fn a_project_inside_a_larger_repository_gets_an_anchored_path_rule() {
        let f = Fixture::new("subfolder");
        let top = f.repository().to_owned();
        let project = top.join("apps/my app");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(ensure_reporting(&project).unwrap().1, Ignored::Added);
        let exclude = fs::read_to_string(top.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("\n/apps/my app/.tmp/\n"), "{exclude}");
        assert_eq!(
            rule(Path::new("/r"), Path::new("/r/#odd *dir!")),
            Some("/\\#odd \\*dir!/.tmp/".to_owned())
        );
    }

    #[test]
    fn a_folder_in_no_repository_needs_no_rule() {
        let f = Fixture::new("plain");
        assert_eq!(ensure_reporting(&f.0).unwrap().1, Ignored::NotRepository);
    }

    #[test]
    fn an_unwritable_exclude_file_does_not_block_the_directory() {
        let f = Fixture::new("readonly");
        let top = f.repository();
        // The exclude path is a directory: it can be neither read nor appended to.
        fs::create_dir(top.join(".git/info/exclude")).unwrap();
        let (path, ignored) = ensure_reporting(top).unwrap();
        assert_eq!(ignored, Ignored::Unwritable);
        assert!(path.is_dir());
    }

    #[test]
    fn scratch_directories_are_private_unique_and_named_by_prefix() {
        let f = Fixture::new("scratch");
        let a = scratch(&f.0, "command").unwrap();
        let b = scratch(&f.0, "command").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent().unwrap(), f.0.join(".tmp"));
        assert!(a
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("command-"));
        assert_eq!(
            fs::metadata(&a).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(scratch(&f.0, "../escape").is_err());
        assert!(scratch(&f.0, "").is_err());
    }

    #[test]
    fn every_temp_variable_points_at_the_scratch() {
        let tmp = Path::new("/work/project/.tmp/command-1");
        let set = variables(tmp);
        for name in [
            "TMPDIR",
            "TMP",
            "TEMP",
            "TEMPDIR",
            "GOTMPDIR",
            "npm_config_tmp",
        ] {
            assert!(
                set.iter().any(|(k, v)| *k == name && v == tmp.as_os_str()),
                "{name}"
            );
        }
        assert_eq!(set.len(), VARIABLES.len());
    }

    #[test]
    fn the_system_temp_directories_are_recognised_lexically() {
        for yes in [
            "/tmp",
            "/tmp/x",
            "/var/tmp/a/b",
            "/tmp/../tmp/x",
            "/var//tmp/x",
            "/work/../tmp/y",
        ] {
            assert!(is_system_temp(Path::new(yes)), "{yes}");
        }
        for no in [
            "/work/project/.tmp",
            "/tmpfoo/x",
            "/var/tmpx",
            "relative/tmp",
            "/home/u/tmp",
            "/tmp/../work",
        ] {
            assert!(!is_system_temp(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn a_marker_above_the_scratch_does_not_make_the_scratch_project_storage() {
        let project = Path::new("/work/project");
        assert!(path_in_scratch_of(project, Path::new("/work/project/.tmp")));
        assert!(path_in_scratch_of(
            project,
            Path::new("/work/project/.tmp/command-1/home")
        ));
        // Only the project's own top-level scratch; anything else below it is still storage.
        assert!(!path_in_scratch_of(
            project,
            Path::new("/work/project/src/.tmp/x")
        ));
        assert!(!path_in_scratch_of(
            project,
            Path::new("/work/project/.tmpfile/x")
        ));
        assert!(!path_in_scratch_of(project, Path::new("/work/project")));
        assert!(!path_in_scratch_of(
            project,
            Path::new("/work/other/.tmp/x")
        ));
        // A marker at a directory inside the scratch is a different ancestor: the path does
        // not continue through that ancestor's own `.tmp`.
        // The user-level scratch root of a home directory that is itself a project.
        let home = Path::new("/home/u");
        assert!(path_in_scratch_of(
            home,
            Path::new("/home/u/.cache/cortex-scratch/ct.1/home")
        ));
        assert!(!path_in_scratch_of(
            home,
            Path::new("/home/u/.cache/other/x")
        ));
        assert!(!path_in_scratch_of(home, Path::new("/home/u/.cache")));
        assert!(!path_in_scratch_of(
            home,
            Path::new("/home/u/work/.cache/cortex-scratch/x")
        ));
        let nested = Path::new("/work/project/.tmp/command-1/fixture");
        assert!(!path_in_scratch_of(
            nested,
            Path::new("/work/project/.tmp/command-1/fixture/config")
        ));
    }

    #[test]
    fn an_anonymous_spool_has_no_path_and_works_as_a_child_stdout() {
        use std::io::{Read, Seek, SeekFrom};
        let mut spool = anonymous_spool().unwrap();
        let status = std::process::Command::new("/bin/echo")
            .arg("spooled")
            .stdout(spool.try_clone().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        spool.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        spool.read_to_string(&mut text).unwrap();
        assert_eq!(text, "spooled\n");
        assert!(fs::read_link(format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&spool)
        ))
        .unwrap()
        .to_string_lossy()
        .starts_with("/memfd:"));
    }
}

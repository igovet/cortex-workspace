//! Local Git effects and filesystem witnesses for native task worktrees.
use crate::{error::refuse, CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    os::fd::OwnedFd,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "workspace_worktree_git/integration.rs"]
pub(super) mod integration;
#[path = "workspace_worktree_git/ordinary.rs"]
pub(super) mod ordinary;
#[path = "workspace_worktree_git/release.rs"]
pub mod release;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Worktree {
    pub id: String,
    pub path: PathBuf,
    pub branch: String,
    pub base_sha: String,
    common: PathBuf,
    // A recreated checkout starts at the retained tip, not at its comparison base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordinary_baseline: Option<OrdinaryBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordinary_target_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordinary_target_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordinary_batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordinary_declared_scope: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) review_empty_directories: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(super) review_exact_inputs: std::collections::BTreeMap<String, integration::Fingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_common_identity: Option<(u64, u64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum OrdinaryBaseline {
    // The marker is deliberately invalid as an old path-to-fingerprint map.
    // A downgraded binary therefore cannot mistake an omitted baseline for HEAD.
    Journal { manifest_version: u32 },
    Legacy(ordinary::Baseline),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Witness {
    admin: PathBuf,
    tree: (u64, u64),
    admin_identity: (u64, u64),
    common_identity: (u64, u64),
    gitfile_identity: (u64, u64),
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args([
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.untrackedCache=false",
        ])
        .args([
            "-c",
            "core.sparseCheckout=false",
            "-c",
            "index.sparse=false",
        ])
        .arg("-C")
        .arg(root);
    cmd
}

fn run(cmd: &mut Command) -> CoreResult<Output> {
    const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
    let mut child = cmd
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|_| CoreError::Refused("worktree_git_unavailable"))?;
    let mut pipe = child.stdout.take().expect("stdout was piped");
    let mut status = None;
    let result = (|| -> CoreResult<Output> {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return refuse("worktree_git_failed");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stdout = Vec::new();
        let mut buf = [0; 8192];
        let mut eof = false;
        loop {
            if !eof {
                match pipe.read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(n) if stdout.len() + n <= OUTPUT_LIMIT => {
                        stdout.extend_from_slice(&buf[..n])
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    _ => return refuse("worktree_git_failed"),
                }
            }
            if status.is_none() {
                status = child
                    .try_wait()
                    .map_err(|_| CoreError::Refused("worktree_git_failed"))?;
            }
            if let Some(status) = status.filter(|_| eof) {
                return Ok(Output {
                    status,
                    stdout,
                    stderr: Vec::new(),
                });
            }
            if Instant::now() >= deadline {
                return refuse("worktree_git_timeout");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    })();
    if result.is_err() && status.is_none() {
        // Only this private Git process group and any builtin child.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.wait();
    }
    result
}

fn checked(cmd: &mut Command) -> CoreResult<Vec<u8>> {
    let out = run(cmd)?;
    if !out.status.success() {
        return refuse("worktree_git_failed");
    }
    Ok(out.stdout)
}

fn line(root: &Path, args: &[&str]) -> CoreResult<String> {
    let bytes = checked(git(root).args(args))?;
    let raw = bytes
        .strip_suffix(b"\n")
        .ok_or(CoreError::Refused("worktree_git_failed"))?;
    let text = std::str::from_utf8(raw).map_err(|_| CoreError::Refused("worktree_git_failed"))?;
    if text.is_empty() || text.contains(['\n', '\r', '\0']) {
        return refuse("worktree_git_failed");
    }
    Ok(text.to_owned())
}

pub(crate) fn check_project_branch(root: &Path, branch: &str) -> CoreResult<()> {
    if !root.join(".git").exists() {
        return refuse("project_branch_changed");
    }
    let head = line(root, &["symbolic-ref", "--quiet", "HEAD"]);
    if head
        .as_deref()
        .ok()
        .and_then(|head| head.strip_prefix("refs/heads/"))
        != Some(branch)
    {
        return refuse("project_branch_changed");
    }
    Ok(())
}

fn slug(text: &str) -> String {
    let mut result = String::new();
    let mut separator = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            if separator && !result.is_empty() {
                result.push('-');
            }
            result.push(c.to_ascii_lowercase());
            if result.len() >= 40 {
                break;
            }
            separator = false;
        } else {
            separator = true;
        }
    }
    if result.is_empty() {
        "task".into()
    } else {
        result
    }
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

// Walk each prefix, not a caller-provided canonicalization that follows a symlink
// at any missing mkdir component. Check the nearest existing directory for Git.
fn safe_parent(path: &Path, logical: &Path, create: bool) -> CoreResult<()> {
    if !path.is_absolute()
        || path == Path::new("/")
        || path.starts_with(logical)
        || path.to_str().is_none_or(|p| p.contains(['\n', '\r', '\0']))
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::RootDir))
    {
        return refuse("unsafe_worktree_root");
    }
    let mut current = PathBuf::new();
    let mut existing = PathBuf::new();
    for c in path.components() {
        current.push(c);
        match current.symlink_metadata() {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => existing = current.clone(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return refuse("unsafe_worktree_root"),
        }
        if current != Path::new("/") && !absent(&current.join(".git")) {
            return refuse("unsafe_worktree_root");
        }
    }
    if run(git(&existing).args(["rev-parse", "--git-dir"]))?
        .status
        .success()
    {
        return refuse("unsafe_worktree_root");
    }
    if create {
        // A provision starts only below a canonical root; verify again after mkdir.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| CoreError::Refused("unsafe_worktree_root"))?;
        if path.canonicalize().ok().as_deref() != Some(path) {
            return refuse("unsafe_worktree_root");
        }
    }
    Ok(())
}

/// Observe the base for automatic shared-checkout work at the registered root.
pub(crate) fn observe_sprint_checkout_base(root: &Path) -> CoreResult<(String, String)> {
    let identity = checked(git(root).args([
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-path",
        "MERGE_HEAD",
        "--git-path",
        "CHERRY_PICK_HEAD",
        "--git-path",
        "REVERT_HEAD",
        "--git-path",
        "rebase-merge",
        "--git-path",
        "rebase-apply",
        "--git-path",
        "sequencer",
        "--git-path",
        "BISECT_LOG",
    ]))?;
    let identity =
        String::from_utf8(identity).map_err(|_| CoreError::Refused("sprint_checkout_changed"))?;
    let mut paths = identity.lines().map(Path::new);
    if paths.next() != Some(root) || paths.clone().count() != 7 {
        return refuse("sprint_checkout_changed");
    }
    for path in paths {
        match fs::symlink_metadata(path) {
            Err(error) if path.is_absolute() && error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return refuse("sprint_checkout_changed"),
        }
    }

    let status = checked(git(root).env("GIT_OPTIONAL_LOCKS", "0").args([
        "status",
        "--porcelain=v2",
        "--branch",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ]))?;
    let status =
        String::from_utf8(status).map_err(|_| CoreError::Refused("sprint_checkout_changed"))?;
    let mut head = None;
    let mut branch = None;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("# branch.oid ") {
            head = (matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit()))
                .then_some(value);
        } else if let Some(value) = line.strip_prefix("# branch.head ") {
            branch = (!value.is_empty() && value != "(detached)").then_some(value);
        } else if !line.starts_with("# branch.upstream ") && !line.starts_with("# branch.ab ") {
            return refuse("sprint_checkout_changed");
        }
    }
    let head = head.ok_or(CoreError::Refused("sprint_checkout_changed"))?;
    let branch = branch.ok_or(CoreError::Refused("sprint_checkout_changed"))?;
    Ok((branch.to_owned(), head.to_owned()))
}

pub(crate) fn plan(
    root: &Path,
    machine: &Path,
    project: &str,
    draft: &str,
    title: &str,
) -> CoreResult<Worktree> {
    plan_at(root, machine, project, draft, title, None)
}

pub(crate) fn plan_existing(
    root: &Path,
    machine: &Path,
    project: &str,
    draft: &str,
    title: &str,
    branch: &str,
) -> CoreResult<Worktree> {
    let head = exact_local_head(root, branch)?;
    plan_checkout(
        root,
        machine,
        project,
        draft,
        title,
        Some(&head),
        Some(branch),
    )
}

fn exact_local_head(root: &Path, branch: &str) -> CoreResult<String> {
    // Reject Git's checkout shorthand and option-like branch names before
    // passing the short name to worktree add.
    if branch.starts_with('-') || branch == "HEAD" || branch.contains("@{") {
        return refuse("worktree_branch_unavailable");
    }
    let reference = format!("refs/heads/{branch}");
    checked(git(root).args(["check-ref-format", &reference]))
        .map_err(|_| CoreError::Refused("worktree_branch_unavailable"))?;
    let symbolic = run(git(root).args(["symbolic-ref", "--quiet", &reference]))?;
    if symbolic.status.code() != Some(1) {
        return refuse("worktree_branch_unavailable");
    }
    let head = line(root, &["show-ref", "--verify", "--hash", &reference])
        .map_err(|_| CoreError::Refused("worktree_branch_unavailable"))?;
    if line(root, &["cat-file", "-t", &head]).as_deref().ok() != Some("commit") {
        return refuse("worktree_branch_unavailable");
    }
    Ok(head)
}

fn worktree_registered_at(root: &Path, path: &Path) -> CoreResult<bool> {
    let listing = checked(git(root).args(["worktree", "list", "--porcelain", "-z"]))?;
    Ok(listing
        .split(|byte| *byte == 0)
        .any(|field| field.strip_prefix(b"worktree ") == Some(path.as_os_str().as_bytes())))
}

fn check_branch_occupancy(root: &Path, branch: &str, expected: Option<&Path>) -> CoreResult<()> {
    let listing = checked(git(root).args(["worktree", "list", "--porcelain", "-z"]))?;
    let reference = format!("branch refs/heads/{branch}");
    let mut path = None;
    let mut matched = false;
    for field in listing.split(|b| *b == 0) {
        if let Some(raw) = field.strip_prefix(b"worktree ") {
            path = Some(Path::new(std::ffi::OsStr::from_bytes(raw)));
        } else if field == reference.as_bytes() {
            if matched || expected.is_none() || path != expected {
                return refuse("worktree_branch_occupied");
            }
            matched = true;
        } else if field.is_empty() {
            path = None;
        }
    }
    if expected.is_some() && !matched {
        return refuse("worktree_uncertain");
    }
    Ok(())
}

pub(super) fn rework_base(root: &Path, target: Option<&str>, in_place: bool) -> CoreResult<String> {
    let Some(target) = target else {
        return line(root, &["rev-parse", "--verify", "HEAD^{commit}"]);
    };
    let reference = format!("refs/heads/{target}");
    checked(git(root).args(["check-ref-format", &reference]))?;
    let head = line(
        root,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
    .map_err(|_| CoreError::Refused("rework_target_unavailable"))?;
    if in_place
        && line(root, &["symbolic-ref", "--quiet", "HEAD"])
            .ok()
            .as_deref()
            != Some(&reference)
    {
        return refuse("rework_target_not_checked_out");
    }
    Ok(head)
}

pub(super) fn plan_at(
    root: &Path,
    machine: &Path,
    project: &str,
    draft: &str,
    title: &str,
    base: Option<&str>,
) -> CoreResult<Worktree> {
    plan_checkout(root, machine, project, draft, title, base, None)
}

fn plan_checkout(
    root: &Path,
    machine: &Path,
    project: &str,
    draft: &str,
    title: &str,
    base: Option<&str>,
    selected_branch: Option<&str>,
) -> CoreResult<Worktree> {
    if machine == Path::new("/") {
        return refuse("unsafe_worktree_root");
    }
    let top = line(root, &["rev-parse", "--show-toplevel"]).map_err(|e| {
        if e.code() == "worktree_git_failed" {
            CoreError::Refused("worktree_git_required")
        } else {
            e
        }
    })?;
    if Path::new(&top) != root {
        return refuse("worktree_git_required");
    }
    let base_sha = match base {
        Some(sha) => sha.to_owned(),
        None => line(root, &["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|_| CoreError::Refused("worktree_head_unborn"))?,
    };
    if !matches!(base_sha.len(), 40 | 64) || !base_sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return refuse("worktree_git_failed");
    }
    let common = git_path(root, "--git-common-dir")?;
    let key = crate::ProjectKey::new(root, crate::StoreChannel::Release)
        .map_err(|_| CoreError::Refused("worktree_git_metadata_unsafe"))?;
    if common != key.root().join(".git")
        || identity(&common, true).is_err()
        || common.canonicalize().ok().as_ref() != Some(&common)
    {
        return refuse("worktree_git_metadata_unsafe");
    }
    let repo = crate::digest(common.as_os_str().as_encoded_bytes());
    let suffix = crate::digest(draft.as_bytes());
    let leaf = format!("{}-{}", slug(title), &suffix[..12]);
    let branch = selected_branch.map_or_else(|| format!("cw/{leaf}"), str::to_owned);
    let parent = machine.join(&repo[..16]);
    safe_parent(&parent, root, false)?;
    let path = parent.join(&leaf);
    if !absent(&path) {
        return refuse("worktree_collision");
    }
    let selected_common_identity = if selected_branch.is_some() {
        check_branch_occupancy(root, &branch, None)?;
        Some(identity(&common, true)?)
    } else {
        let reference = format!("refs/heads/{branch}");
        checked(git(root).args(["check-ref-format", &reference]))?;
        let out = run(git(root).args(["show-ref", "--verify", "--quiet", &reference]))?;
        if out.status.success() {
            return refuse("worktree_collision");
        }
        if out.status.code() != Some(1) {
            return refuse("worktree_git_failed");
        }
        None
    };
    let path_digest = crate::digest(path.as_os_str().as_encoded_bytes());
    // Match the machine Git checkout catalogue, without using it as authority.
    let id = format!("{project}:wt:{}", &path_digest[..16]);
    Ok(Worktree {
        id,
        path,
        branch,
        retained_head: selected_branch.map(|_| base_sha.clone()),
        ordinary_baseline: None,
        ordinary_target_ref: None,
        ordinary_target_root: None,
        ordinary_batch_id: None,
        ordinary_declared_scope: None,
        review_empty_directories: None,
        review_exact_inputs: Default::default(),
        base_sha,
        common,
        selected_common_identity,
    })
}

fn git_path(root: &Path, option: &str) -> CoreResult<PathBuf> {
    Ok(PathBuf::from(line(
        root,
        &["rev-parse", "--path-format=absolute", option],
    )?))
}

fn directory_contains_only(path: &Path, names: &[&str]) -> CoreResult<bool> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !names.iter().any(|name| entry.file_name() == *name) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn identity(path: &Path, directory: bool) -> CoreResult<(u64, u64)> {
    let m = path
        .symlink_metadata()
        .map_err(|_| CoreError::Refused("worktree_unavailable"))?;
    if if directory {
        !m.is_dir()
    } else {
        !m.is_file() || m.nlink() != 1
    } {
        return refuse("worktree_unavailable");
    }
    Ok((m.dev(), m.ino()))
}

impl Worktree {
    pub(crate) fn projection(&self) -> Value {
        json!({"id":self.id,"kind":"worktree","path":self.path,"branch":self.branch,
               "baseSha":self.base_sha,"createdByWorkspace":true})
    }

    fn observe_registration(&self, logical: &Path) -> CoreResult<Witness> {
        let t = &self.path;
        let gitfile = t.join(".git");
        // A copy the runtime detached to free its branch returns to it as soon as
        // the branch is free; until then it is valid only at the released commit.
        if !t.starts_with(logical) {
            release::reattach(t, logical);
        }
        let attached = line(t, &["symbolic-ref", "--quiet", "HEAD"])
            .ok()
            .as_deref()
            == Some(format!("refs/heads/{}", self.branch).as_str());
        let released = !attached && release::detached_by_release(t, &self.branch);
        let tree = identity(t, true)?;
        let gitfile_identity = identity(&gitfile, false)?;
        if t.starts_with(logical)
            || t.canonicalize()? != *t
            || git_path(logical, "--git-common-dir")? != self.common
            || git_path(t, "--git-common-dir")? != self.common
            || Path::new(&line(t, &["rev-parse", "--show-toplevel"])?) != t
            || !(attached || released)
        {
            return refuse("worktree_unavailable");
        }
        let admin = git_path(t, "--absolute-git-dir")?;
        if admin.parent() != Some(self.common.join("worktrees").as_path())
            || admin.canonicalize()? != admin
            || fs::read(admin.join("gitdir"))? != format!("{}\n", gitfile.display()).as_bytes()
        {
            return refuse("worktree_unavailable");
        }
        let common_identity = identity(&self.common, true)?;
        if let Some(expected) = self.selected_common_identity {
            if expected != common_identity {
                return refuse("worktree_unavailable");
            }
            if attached {
                check_branch_occupancy(logical, &self.branch, Some(t))
                    .map_err(|_| CoreError::Refused("worktree_unavailable"))?;
            }
        }
        let admin_identity = identity(&admin, true)?;
        Ok(Witness {
            admin,
            tree,
            admin_identity,
            common_identity,
            gitfile_identity,
        })
    }

    fn observe(&self, logical: &Path) -> CoreResult<Witness> {
        let witness = self.observe_registration(logical)?;
        checked(git(&self.path).args(["merge-base", "--is-ancestor", &self.base_sha, "HEAD"]))?;
        Ok(witness)
    }

    pub(crate) fn verify(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        if self.observe(logical).as_ref().ok() != Some(witness) {
            return refuse("worktree_unavailable");
        }
        Ok(())
    }

    fn initial_head(&self) -> &str {
        self.retained_head.as_deref().unwrap_or(&self.base_sha)
    }

    fn branch_head(&self, logical: &Path, witness: &Witness) -> CoreResult<String> {
        if git_path(logical, "--git-common-dir")? != self.common
            || self.common.canonicalize().ok().as_ref() != Some(&self.common)
            || identity(&self.common, true)? != witness.common_identity
        {
            return refuse("worktree_unavailable");
        }
        let reference = format!("refs/heads/{}", self.branch);
        checked(git(logical).args(["check-ref-format", &reference]))?;
        let symbolic = run(git(logical).args(["symbolic-ref", "--quiet", &reference]))?;
        if symbolic.status.code() != Some(1) {
            return refuse("worktree_unavailable");
        }
        let head = line(logical, &["show-ref", "--verify", "--hash", &reference])?;
        checked(git(logical).args(["merge-base", "--is-ancestor", &self.base_sha, &head]))?;
        Ok(head)
    }

    /// Use a new owned directory, but only the branch proved by the old binding
    /// and the exact tip recorded when Workspace removed that checkout.
    pub(super) fn restore_branch(
        mut self,
        logical: &Path,
        old: &Worktree,
        witness: &Witness,
        head: &str,
    ) -> CoreResult<Self> {
        if self.common != old.common
            || !absent(&old.path)
            || !absent(&witness.admin)
            || old.branch_head(logical, witness).as_deref().ok() != Some(head)
        {
            return refuse("worktree_unavailable");
        }
        self.branch = old.branch.clone();
        self.selected_common_identity = old.selected_common_identity;
        self.retained_head = Some(head.to_owned());
        Ok(self)
    }

    pub(crate) fn verify_initial(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        self.verify(logical, witness)?;
        if line(&self.path, &["rev-parse", "HEAD"])? != self.initial_head() {
            return refuse("worktree_uncertain");
        }
        Ok(())
    }

    pub(crate) fn provision(&self, logical: &Path) -> CoreResult<Witness> {
        self.check_selected_branch(logical)?;
        self.provision_prechecked(logical, true)
    }

    pub(super) fn provision_review(&self, logical: &Path) -> CoreResult<Witness> {
        self.provision_prechecked(logical, false)
    }

    fn check_selected_branch(&self, logical: &Path) -> CoreResult<()> {
        if let Some(expected) = self.selected_common_identity {
            if git_path(logical, "--git-common-dir")? != self.common
                || identity(&self.common, true)? != expected
                || exact_local_head(logical, &self.branch)? != self.initial_head()
            {
                return refuse("worktree_branch_unavailable");
            }
            check_branch_occupancy(logical, &self.branch, None)?;
        }
        Ok(())
    }

    fn provision_prechecked(&self, logical: &Path, materialize: bool) -> CoreResult<Witness> {
        safe_parent(
            self.path
                .parent()
                .ok_or(CoreError::Refused("unsafe_worktree_root"))?,
            logical,
            true,
        )?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&self.path)
            .map_err(|_| CoreError::Refused("worktree_uncertain"))?;
        let created = identity(&self.path, true)?;
        // No checkout until the linked branch's effective config can be inspected.
        let mut add = git(logical);
        add.args(["worktree", "add", "--no-checkout"]);
        if self.retained_head.is_some() {
            // No force or branch creation: Git refuses a branch checked out
            // elsewhere. Verify the exact checkout and tip below.
            add.args(["--no-guess-remote", "--"])
                .arg(&self.path)
                .arg(&self.branch);
        } else {
            add.args(["-b", &self.branch, "--"])
                .arg(&self.path)
                .arg(&self.base_sha);
        }
        if let Err(error) = checked(&mut add) {
            // Git can refuse an existing branch checked out elsewhere. Undo
            // only our still-empty reservation, never Git metadata or a branch.
            if self.retained_head.is_some()
                && identity(&self.path, true).ok() == Some(created)
                && fs::remove_dir(&self.path).is_ok()
                && error.code() == "worktree_git_failed"
                && self.selected_common_identity.is_some()
                && check_branch_occupancy(logical, &self.branch, None)
                    .is_err_and(|error| error.code() == "worktree_branch_occupied")
                && !worktree_registered_at(logical, &self.path)?
            {
                return refuse("worktree_branch_occupied");
            }
            return Err(error);
        }
        let registration = self.observe_registration(logical)?;
        if registration.tree != created {
            return refuse("worktree_uncertain");
        }
        no_submounts(&self.path)?;
        let head = line(&self.path, &["rev-parse", "--verify", "HEAD"]);
        if head.as_deref().ok() != Some(self.initial_head()) {
            if self.retained_head.is_some()
                && head
                    .as_ref()
                    .err()
                    .is_none_or(|error| error.code() == "worktree_git_failed")
            {
                self.remove_empty_registration(logical, &registration)?;
                return refuse("worktree_branch_unavailable");
            }
            return refuse("worktree_uncertain");
        }
        if materialize {
            let cmd = &mut git(&self.path);
            neutralize_filters(&self.path, cmd)?;
            checked(
                git(&self.path)
                    .arg("--work-tree")
                    .arg(&self.path)
                    .args(["read-tree", self.initial_head()]),
            )?;
            checked(
                cmd.arg("--work-tree")
                    .arg(&self.path)
                    .args(["checkout-index", "--all"]),
            )?;
        }
        if line(&self.path, &["rev-parse", "HEAD"])? != self.initial_head() {
            return refuse("worktree_uncertain");
        }
        let witness = self.observe(logical)?;
        if witness.tree != created {
            return refuse("worktree_uncertain");
        }
        Ok(witness)
    }
}

// Only Git builtins. Strip inherited config, suppress hooks/fsmonitor and override
// every effective filter key after onbranch/includeIf sees the *new* branch.
fn neutralize_filters(path: &Path, cmd: &mut Command) -> CoreResult<()> {
    let out = run(git(path).args([
        "config",
        "-z",
        "--name-only",
        "--get-regexp",
        r"^filter\..*\.(clean|smudge|process|required)$",
    ]))?;
    if out.status.code() == Some(1) && out.stdout.is_empty() {
        return Ok(());
    }
    if !out.status.success() {
        return refuse("worktree_git_failed");
    }
    for key in out.stdout.split(|b| *b == 0).filter(|k| !k.is_empty()) {
        let key =
            std::str::from_utf8(key).map_err(|_| CoreError::Refused("worktree_git_failed"))?;
        if key.contains(['=', '\n', '\r']) {
            return refuse("worktree_git_failed");
        }
        let value = if key.ends_with(".required") {
            "false"
        } else {
            ""
        };
        cmd.args(["-c", &format!("{key}={value}")]);
    }
    Ok(())
}

/// A bounded, content-free summary of what a worker has changed in its isolated
/// copy: changed paths with their status and added/removed line counts. Observation
/// only; it never alters the checkout.
pub fn change_summary(root: &Path) -> CoreResult<serde_json::Value> {
    const LIMIT: usize = 60;
    let mut status = git(root);
    status.args(["status", "--porcelain=v1", "-z", "--untracked-files=all"]);
    neutralize_filters(root, &mut status)?;
    let raw = checked(&mut status)?;
    let mut counts = std::collections::BTreeMap::new();
    let mut numstat = git(root);
    numstat.args([
        "diff",
        "--numstat",
        "--no-ext-diff",
        "--no-textconv",
        "-z",
        "HEAD",
    ]);
    neutralize_filters(root, &mut numstat)?;
    if let Ok(out) = checked(&mut numstat) {
        // `added\tremoved\tpath\0`; renames use an empty path and two following fields.
        for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let text = String::from_utf8_lossy(record);
            let mut parts = text.splitn(3, '\t');
            if let (Some(added), Some(removed), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            {
                counts.insert(path.to_owned(), (added.to_owned(), removed.to_owned()));
            }
        }
    }
    let mut files = Vec::new();
    let mut total = 0usize;
    for record in raw.split(|b| *b == 0).filter(|r| r.len() > 3) {
        total += 1;
        if files.len() >= LIMIT {
            continue;
        }
        let code = String::from_utf8_lossy(&record[..2]).trim().to_owned();
        let path = String::from_utf8_lossy(&record[3..]).into_owned();
        let mut item = serde_json::json!({"path":path,"status":code});
        if let Some((added, removed)) = counts.get(&path) {
            item["added"] = serde_json::json!(added);
            item["removed"] = serde_json::json!(removed);
        }
        files.push(item);
    }
    Ok(serde_json::json!({"changed_files":total,"files":files,"clipped":total>files.len()}))
}

impl Worktree {
    fn remove_empty_registration(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        // Git's non-forced worktree removal treats absent tracked files as
        // changes even after --no-checkout. Only compensate an exact witnessed
        // registration with no index, working files or operations in flight.
        let admin_files = ["HEAD", "commondir", "gitdir"];
        no_submounts(&self.path)?;
        no_submounts(&witness.admin)?;
        if self.observe_registration(logical).as_ref().ok() != Some(witness)
            || !directory_contains_only(&self.path, &[".git"])?
            || !directory_contains_only(
                &witness.admin,
                &["HEAD", "commondir", "gitdir", "logs", "refs"],
            )?
        {
            return refuse("worktree_uncertain");
        }
        for file in admin_files {
            identity(&witness.admin.join(file), false)?;
        }
        // Git may create a HEAD reflog and an empty refs directory during add.
        let refs = witness.admin.join("refs");
        let logs = witness.admin.join("logs");
        if !absent(&refs) {
            identity(&refs, true)?;
            if !directory_contains_only(&refs, &[])? {
                return refuse("worktree_uncertain");
            }
        }
        if !absent(&logs) {
            identity(&logs, true)?;
            if !directory_contains_only(&logs, &["HEAD"])? {
                return refuse("worktree_uncertain");
            }
            if !absent(&logs.join("HEAD")) {
                identity(&logs.join("HEAD"), false)?;
            }
        }
        // Move only this linked worktree's HEAD to a verified unborn ref.
        // Git then sees an empty, clean checkout and can remove it normally.
        // The shared branch is neither advanced nor deleted.
        let abandoned = format!(
            "refs/heads/cw/abandoned-{}",
            crate::digest(self.id.as_bytes())
        );
        let branch = format!("refs/heads/{}", self.branch);
        let zero = "0".repeat(self.initial_head().len());
        let transaction = format!(
            "start\noption no-deref\nverify {abandoned} {zero}\noption no-deref\n\
             symref-update HEAD {abandoned} ref {branch}\nprepare\ncommit\n"
        );
        let (input, mut writer) = UnixStream::pair()?;
        writer.write_all(transaction.as_bytes())?;
        drop(writer);
        checked(
            git(&self.path)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::from(OwnedFd::from(input))),
        )?;
        let mut remove = git(logical);
        neutralize_filters(logical, &mut remove)?;
        neutralize_filters(&self.path, &mut remove)?;
        if identity(&self.path, true)? != witness.tree
            || identity(&self.path.join(".git"), false)? != witness.gitfile_identity
            || identity(&witness.admin, true)? != witness.admin_identity
            || identity(&self.common, true)? != witness.common_identity
            || line(&self.path, &["symbolic-ref", "--quiet", "HEAD"])? != abandoned
        {
            return refuse("worktree_uncertain");
        }
        no_submounts(&self.path)?;
        checked(remove.args(["worktree", "remove", "--"]).arg(&self.path))?;
        if !absent(&self.path)
            || !absent(&witness.admin)
            || worktree_registered_at(logical, &self.path)?
        {
            return refuse("worktree_uncertain");
        }
        Ok(())
    }

    pub(super) fn check_remove(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        self.check_remove_with(logical, witness, false)
    }

    /// `ignored_ok` lets gitignored files (build output, dependencies) go with the folder;
    /// tracked changes and untracked files still refuse.
    pub(super) fn check_remove_with(
        &self,
        logical: &Path,
        witness: &Witness,
        ignored_ok: bool,
    ) -> CoreResult<()> {
        if absent(&self.path) {
            return refuse("worktree_missing");
        }
        self.verify(logical, witness)?;
        no_submounts(&self.path)?;
        const OCCUPIED: &[&str] = &[
            "locked",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
            "BISECT_START",
            "index.lock",
            "HEAD.lock",
        ];
        if OCCUPIED
            .iter()
            .any(|name| !absent(&witness.admin.join(name)))
        {
            return refuse("worktree_occupied");
        }
        // Ignored and untracked entries are local work too. Do not let an
        // assume-unchanged or sparse index suppress the cleanliness witness.
        let index = checked(git(&self.path).args(["ls-files", "-v", "-z"]))?;
        let mut cmd = git(&self.path);
        neutralize_filters(&self.path, &mut cmd)?;
        let status = checked(cmd.env("GIT_OPTIONAL_LOCKS", "0").args([
            "status",
            "--porcelain=v1",
            "-z",
            if ignored_ok {
                "--ignored=no"
            } else {
                "--ignored=matching"
            },
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]))?;
        // The runtime's own scratch root (`.tmp`, see `project_tmp`) is created in every
        // checkout a command runs in and is ignored locally. While it holds nothing it is
        // not local work; any content in it still counts.
        let scratch_root_empty = std::fs::symlink_metadata(self.path.join(".tmp"))
            .is_ok_and(|m| m.is_dir())
            && std::fs::read_dir(self.path.join(".tmp")).is_ok_and(|mut d| d.next().is_none());
        let local_work = status
            .split(|b| *b == 0)
            .any(|r| !r.is_empty() && !(scratch_root_empty && r == b"!! .tmp/"));
        if index
            .split(|b| *b == 0)
            .any(|r| !r.is_empty() && !r.starts_with(b"H "))
            || local_work
        {
            return refuse("worktree_dirty");
        }
        self.verify(logical, witness)
    }

    /// Compensate only our newly witnessed, unchanged provision. Never force
    /// removal or delete a branch someone advanced after it was prepared.
    pub(super) fn abandon_initial(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        self.verify_initial(logical, witness)?;
        self.remove(logical, witness)?;
        if self.retained_head.is_none() {
            checked(git(logical).args([
                "update-ref",
                "-d",
                &format!("refs/heads/{}", self.branch),
                &self.base_sha,
            ]))?;
        }
        Ok(())
    }

    pub(super) fn remove(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        self.remove_with_head(logical, witness, false, false)
            .map(|_| ())
    }

    /// The caller verified all entries against the retained review snapshot and
    /// confirmed that the review engine can no longer reach this checkout.
    pub(super) fn remove_review(&self, logical: &Path, witness: &Witness) -> CoreResult<()> {
        self.verify_initial(logical, witness)?;
        no_submounts(&self.path)?;
        no_submounts(&witness.admin)?;
        for entry in fs::read_dir(&witness.admin)? {
            if !matches!(
                entry?.file_name().to_str(),
                Some("HEAD" | "commondir" | "gitdir" | "index" | "logs" | "refs")
            ) {
                return refuse("worktree_occupied");
            }
        }
        let mut remove = git(logical);
        neutralize_filters(logical, &mut remove)?;
        checked(
            remove
                .args(["worktree", "remove", "--force", "--"])
                .arg(&self.path),
        )?;
        if !absent(&self.path) || !absent(&witness.admin) {
            return refuse("worktree_cleanup_unconfirmed");
        }
        check_branch_occupancy(logical, &self.branch, None)?;
        checked(git(logical).args([
            "update-ref",
            "-d",
            &format!("refs/heads/{}", self.branch),
            &self.base_sha,
        ]))?;
        Ok(())
    }

    pub(super) fn review_cleanup_complete(
        &self,
        logical: &Path,
        witness: &Witness,
    ) -> CoreResult<bool> {
        if git_path(logical, "--git-common-dir")? != self.common
            || identity(&self.common, true)? != witness.common_identity
            || !absent(&self.path)
            || !absent(&witness.admin)
            || worktree_registered_at(logical, &self.path)?
        {
            return Ok(false);
        }
        let reference = format!("refs/heads/{}", self.branch);
        let status = run(git(logical).args(["show-ref", "--verify", "--quiet", &reference]))?;
        Ok(status.status.code() == Some(1))
    }

    pub(super) fn remove_with_head(
        &self,
        logical: &Path,
        witness: &Witness,
        keep_head: bool,
        ignored_ok: bool,
    ) -> CoreResult<Option<String>> {
        self.check_remove_with(logical, witness, ignored_ok)?;
        let head = if keep_head {
            Some(self.branch_head(logical, witness)?)
        } else {
            None
        };
        let mut cmd = git(logical);
        neutralize_filters(logical, &mut cmd)?;
        neutralize_filters(&self.path, &mut cmd)?;
        checked(cmd.args(["worktree", "remove", "--"]).arg(&self.path))?;
        if !absent(&self.path) || !absent(&witness.admin) {
            return refuse("worktree_cleanup_unconfirmed");
        }
        // If an external Git writer moved the branch during removal, do not
        // certify either tip as the removed checkout's recoverable state.
        Ok(head.filter(|head| self.branch_head(logical, witness).ok().as_ref() == Some(head)))
    }
}

/// Bytes a directory tree occupies on disk (allocated blocks, symlinks not followed).
pub(super) fn tree_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            total = total.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    total
}

/// Deletion of an owned checkout whose content the caller already proved to be
/// integrated or unchanged. Git's own `worktree remove` has a 30-second ceiling
/// in [`run`], which a checkout with build outputs can exceed.
pub(super) struct Removed {
    pub bytes: u64,
    pub branch_deleted: bool,
}

fn remove_admin(logical: &Path, path: &Path, common: &Path, admin: &Path) -> CoreResult<()> {
    if admin.parent() != Some(common.join("worktrees").as_path())
        || git_path(logical, "--git-common-dir")? != *common
    {
        return refuse("worktree_unavailable");
    }
    if !absent(admin) {
        if no_submounts(admin).is_err()
            || fs::read(admin.join("gitdir")).ok().as_deref()
                != Some(format!("{}\n", path.join(".git").display()).as_bytes())
        {
            return refuse("worktree_unavailable");
        }
        fs::remove_dir_all(admin)?;
    }
    if !absent(admin) || worktree_registered_at(logical, path)? {
        return refuse("worktree_cleanup_unconfirmed");
    }
    Ok(())
}

/// Delete `refs/heads/<branch>` only while it still points at `tip`.
fn delete_branch_at(logical: &Path, branch: &str, tip: &str) -> CoreResult<bool> {
    let reference = format!("refs/heads/{branch}");
    checked(git(logical).args(["check-ref-format", &reference]))?;
    let exists = run(git(logical).args(["show-ref", "--verify", "--quiet", &reference]))?;
    match exists.status.code() {
        Some(1) => return Ok(true),
        Some(0) => {}
        _ => return refuse("worktree_git_failed"),
    }
    if check_branch_occupancy(logical, branch, None).is_err() {
        return Ok(false);
    }
    Ok(
        run(git(logical).args(["update-ref", "-d", &reference, tip]))?
            .status
            .success(),
    )
}

/// Registered linked checkouts of the repository: path, branch (when attached),
/// locked flag. The main checkout is first and is excluded.
pub(crate) fn linked_checkouts(logical: &Path) -> CoreResult<Vec<(PathBuf, Option<String>, bool)>> {
    let listing = checked(git(logical).args(["worktree", "list", "--porcelain", "-z"]))?;
    let mut found = Vec::new();
    let mut current: Option<(PathBuf, Option<String>, bool)> = None;
    for field in listing.split(|b| *b == 0) {
        if let Some(raw) = field.strip_prefix(b"worktree ") {
            if let Some(entry) = current.take() {
                found.push(entry);
            }
            current = Some((PathBuf::from(std::ffi::OsStr::from_bytes(raw)), None, false));
        } else if let Some(entry) = current.as_mut() {
            if let Some(name) = field.strip_prefix(b"branch refs/heads/") {
                entry.1 = String::from_utf8(name.to_vec()).ok();
            } else if field == b"locked" || field.starts_with(b"locked ") {
                entry.2 = true;
            }
        }
    }
    found.extend(current);
    if !found.is_empty() {
        found.remove(0);
    }
    Ok(found)
}

/// A recorded linked checkout whose directory no longer exists: drop only its own
/// administrative entry (what `git worktree prune` would do for this one path).
pub(crate) fn prune_missing_checkout(
    logical: &Path,
    path: &Path,
    branch: &str,
    base_sha: &str,
    admin: &Path,
) -> CoreResult<bool> {
    if !absent(path) {
        return refuse("worktree_occupied");
    }
    let common = git_path(logical, "--git-common-dir")?;
    remove_admin(logical, path, &common, admin)?;
    delete_branch_at(logical, branch, base_sha)
}

/// What an owner would lose by discarding a copy.
#[derive(Clone, Debug)]
pub(crate) struct Loss {
    pub files: Vec<(String, u64)>,
    pub commits: u64,
    pub head: String,
}

impl Loss {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|(_, size)| *size).sum()
    }
    /// Binds the owner's decision to exactly the files, sizes and head shown.
    pub fn digest(&self) -> String {
        crate::digest(
            serde_json::to_vec(&serde_json::json!([self.files, self.commits, self.head]))
                .unwrap_or_default()
                .as_slice(),
        )
    }
}

/// What a copy holds that exists nowhere else: the proof the runtime needs to remove it unasked.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Unique {
    /// Changed paths whose content is neither in the target HEAD nor in the project checkout.
    pub files: Vec<String>,
    /// Commits whose patch is not already in the target HEAD (`git cherry`).
    pub commits: Vec<String>,
}

impl Unique {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.commits.is_empty()
    }
}

/// The blob id of a regular file, without filters; `None` when absent. A link or folder
/// cannot be compared and is reported as an error (treated as unique work by the caller).
fn blob_of(dir: &Path, path: &str) -> CoreResult<Option<String>> {
    let full = dir.join(path);
    match full.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => refuse("worktree_git_failed"),
        Ok(m) if m.is_file() => {
            let out = checked(git(dir).args(["hash-object", "--no-filters", "--", path]))?;
            Ok(Some(String::from_utf8_lossy(&out).trim().to_owned()))
        }
        Ok(_) => refuse("worktree_git_failed"),
    }
}

impl Worktree {
    /// True when Git ignores anything present in the copy (build output, caches, local files).
    /// Its provenance is not judged here, so a copy holding any is never removed unasked.
    pub(crate) fn has_ignored_entries(&self) -> CoreResult<bool> {
        let out = checked(git(&self.path).env("GIT_OPTIONAL_LOCKS", "0").args([
            "status",
            "--porcelain",
            "--ignored=matching",
            "-z",
        ]))?;
        Ok(out.split(|b| *b == 0).any(|e| e.starts_with(b"!! ")))
    }

    /// Everything in the copy that is not already in `root`'s HEAD or checkout. Read only.
    pub(crate) fn unique_work(&self, root: &Path) -> CoreResult<Unique> {
        let loss = self.loss()?;
        let target = line(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let cherry = checked(git(&self.path).args(["cherry", &target, &loss.head]))?;
        let commits = String::from_utf8_lossy(&cherry)
            .lines()
            .filter_map(|l| l.strip_prefix("+ "))
            .map(str::to_owned)
            .collect();
        let mut files = Vec::new();
        for (path, _) in &loss.files {
            let here = blob_of(&self.path, path);
            let present = match here {
                Err(_) => false,
                Ok(here) => {
                    let in_target = {
                        let out = run(git(root).args([
                            "rev-parse",
                            "--verify",
                            "-q",
                            &format!("{target}:{path}"),
                        ]))?;
                        out.status
                            .success()
                            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    };
                    here == in_target || here == blob_of(root, path).unwrap_or(Some("?".into()))
                }
            };
            if !present {
                files.push(path.clone());
            }
        }
        Ok(Unique { files, commits })
    }

    /// The commit checked out in the copy.
    pub(super) fn head_commit(&self) -> CoreResult<String> {
        line(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"])
    }

    /// What discarding the copy would lose: every changed or untracked
    /// non-ignored path with its size, and the commits above the base.
    pub(super) fn loss(&self) -> CoreResult<Loss> {
        let head = self.head_commit()?;
        let mut cmd = git(&self.path);
        neutralize_filters(&self.path, &mut cmd)?;
        let diff = checked(cmd.env("GIT_OPTIONAL_LOCKS", "0").args([
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            &self.base_sha,
        ]))?;
        let mut paths = std::collections::BTreeSet::new();
        for raw in diff.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            paths.insert(String::from_utf8_lossy(raw).into_owned());
        }
        for (code, path) in self.visible_changes()? {
            if code == "??" {
                paths.insert(path);
            }
        }
        let commits: u64 = line(
            &self.path,
            &["rev-list", "--count", &format!("{}..{head}", self.base_sha)],
        )?
        .parse()
        .map_err(|_| CoreError::Refused("worktree_git_failed"))?;
        let files = paths
            .into_iter()
            .map(|path| {
                let size = self
                    .path
                    .join(&path)
                    .symlink_metadata()
                    .map(|m| m.len())
                    .unwrap_or(0);
                (path, size)
            })
            .collect();
        Ok(Loss {
            files,
            commits,
            head,
        })
    }

    /// Write the copy's whole difference from its base (commits, working changes
    /// and untracked files, binary-safe) to `dir/name`. Uses a private index so
    /// the copy itself is not touched. Returns the file and its SHA-256.
    pub(super) fn save_patch(&self, dir: &Path, name: &str) -> CoreResult<(PathBuf, String)> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let index = dir.join(format!(".index-{id}"));
        let staged = dir.join(format!(".{name}.{id}.tmp"));
        let result = (|| -> CoreResult<()> {
            let mut base = git(&self.path);
            neutralize_filters(&self.path, &mut base)?;
            checked(
                base.env("GIT_INDEX_FILE", &index)
                    .args(["read-tree", &self.base_sha]),
            )?;
            let mut add = git(&self.path);
            neutralize_filters(&self.path, &mut add)?;
            checked(
                add.env("GIT_INDEX_FILE", &index)
                    .args(["add", "-A", "--", "."]),
            )?;
            let mut diff = git(&self.path);
            neutralize_filters(&self.path, &mut diff)?;
            let output = format!("--output={}", staged.display());
            checked(diff.env("GIT_INDEX_FILE", &index).args([
                "diff",
                "--cached",
                "--binary",
                "--no-color",
                "--no-renames",
                &output,
                &self.base_sha,
            ]))?;
            Ok(())
        })();
        let _ = fs::remove_file(&index);
        if let Err(error) = result {
            let _ = fs::remove_file(&staged);
            return Err(error);
        }
        let digest = crate::digest(&fs::read(&staged)?);
        let target = dir.join(name);
        fs::rename(&staged, &target)?;
        Ok((target, digest))
    }

    /// Non-ignored changes as `(XY, path)`; empty for a copy equal to HEAD.
    pub(super) fn visible_changes(&self) -> CoreResult<Vec<(String, String)>> {
        let mut cmd = git(&self.path);
        neutralize_filters(&self.path, &mut cmd)?;
        let status = checked(cmd.env("GIT_OPTIONAL_LOCKS", "0").args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]))?;
        let mut records = status.split(|b| *b == 0).filter(|r| !r.is_empty());
        let mut changes = Vec::new();
        while let Some(record) = records.next() {
            if record.len() < 4 {
                return refuse("worktree_git_failed");
            }
            let code = String::from_utf8_lossy(&record[..2]).into_owned();
            let path = String::from_utf8_lossy(&record[3..]).into_owned();
            if code.starts_with(['R', 'C']) {
                records.next();
            }
            changes.push((code, path));
        }
        Ok(changes)
    }

    /// Remove an owned copy after the caller proved its content is integrated or
    /// unchanged. Build outputs and dependency directories go with it.
    pub(super) fn remove_proven(
        &self,
        logical: &Path,
        witness: &Witness,
        resume: bool,
    ) -> CoreResult<Removed> {
        self.remove_checkout(logical, witness, resume, false)
    }

    /// Remove a copy the owner decided to discard: its own `cw/assignment-*`
    /// branch goes too, even when it holds commits no other ref reaches.
    pub(super) fn remove_discarded(
        &self,
        logical: &Path,
        witness: &Witness,
        resume: bool,
    ) -> CoreResult<Removed> {
        if !self.branch.starts_with("cw/assignment-") || self.retained_head.is_some() {
            return refuse("worktree_unavailable");
        }
        self.remove_checkout(logical, witness, resume, true)
    }

    fn remove_checkout(
        &self,
        logical: &Path,
        witness: &Witness,
        resume: bool,
        discard: bool,
    ) -> CoreResult<Removed> {
        let mut bytes = 0;
        if resume {
            // A recorded removal intent already passed its proof. Finish only
            // what it covers: the recorded directory and administrative entry.
            if let Ok(meta) = self.path.symlink_metadata() {
                if !meta.is_dir() || self.path.canonicalize()? != self.path {
                    return refuse("worktree_unavailable");
                }
                no_submounts(&self.path)?;
                bytes = tree_bytes(&self.path);
                fs::remove_dir_all(&self.path)?;
            }
        } else {
            self.verify(logical, witness)?;
            no_submounts(&self.path)?;
            no_submounts(&witness.admin)?;
            if OCCUPIED_ENTRIES
                .iter()
                .any(|name| !absent(&witness.admin.join(name)))
            {
                return refuse("worktree_occupied");
            }
            bytes = tree_bytes(&self.path);
            fs::remove_dir_all(&self.path)?;
        }
        if !absent(&self.path) {
            return refuse("worktree_cleanup_unconfirmed");
        }
        remove_admin(logical, &self.path, &self.common, &witness.admin)?;
        let branch_deleted = if self.retained_head.is_some() {
            false
        } else if discard {
            let reference = format!("refs/heads/{}", self.branch);
            let tip = run(git(logical).args(["rev-parse", "--verify", "--quiet", &reference]))?;
            match tip.status.code() {
                Some(0) => {
                    let tip = String::from_utf8_lossy(&tip.stdout).trim().to_owned();
                    delete_branch_at(logical, &self.branch, &tip)?
                }
                Some(1) => true,
                _ => return refuse("worktree_git_failed"),
            }
        } else {
            delete_branch_at(logical, &self.branch, &self.base_sha)?
        };
        Ok(Removed {
            bytes,
            branch_deleted,
        })
    }

    pub(super) fn prune_missing(&self, logical: &Path, witness: &Witness) -> CoreResult<bool> {
        if self.retained_head.is_some() {
            remove_admin(logical, &self.path, &self.common, &witness.admin)?;
            return Ok(false);
        }
        prune_missing_checkout(
            logical,
            &self.path,
            &self.branch,
            &self.base_sha,
            &witness.admin,
        )
    }
}

/// An unrecorded linked checkout (no store row names it). Removed only when it
/// shows no local change and every commit it holds is reachable from another ref.
pub(crate) fn remove_unrecorded_clean(
    logical: &Path,
    path: &Path,
    branch: Option<&str>,
) -> CoreResult<Removed> {
    let common = git_path(logical, "--git-common-dir")?;
    if path.starts_with(logical)
        || path.canonicalize()? != *path
        || git_path(path, "--git-common-dir")? != common
        || Path::new(&line(path, &["rev-parse", "--show-toplevel"])?) != path
    {
        return refuse("worktree_unavailable");
    }
    let admin = git_path(path, "--absolute-git-dir")?;
    if OCCUPIED_ENTRIES
        .iter()
        .any(|name| !absent(&admin.join(name)))
    {
        return refuse("worktree_occupied");
    }
    no_submounts(path)?;
    let copy = Worktree {
        id: String::new(),
        path: path.to_owned(),
        branch: branch.unwrap_or_default().to_owned(),
        base_sha: String::new(),
        common: common.clone(),
        retained_head: None,
        ordinary_baseline: None,
        ordinary_target_ref: None,
        ordinary_target_root: None,
        ordinary_batch_id: None,
        ordinary_declared_scope: None,
        review_empty_directories: None,
        review_exact_inputs: Default::default(),
        selected_common_identity: None,
    };
    if !copy.visible_changes()?.is_empty() {
        return refuse("worktree_dirty");
    }
    let head = copy.head_commit()?;
    let own = branch.map(|name| format!("refs/heads/{name}"));
    let held =
        checked(git(logical).args(["for-each-ref", "--contains", &head, "--format=%(refname)"]))?;
    let elsewhere = String::from_utf8_lossy(&held)
        .lines()
        .any(|name| Some(name) != own.as_deref());
    if !elsewhere {
        return refuse("worktree_unintegrated_commits");
    }
    let bytes = tree_bytes(path);
    fs::remove_dir_all(path)?;
    remove_admin(logical, path, &common, &admin)?;
    let branch_deleted = match branch {
        Some(name) => delete_branch_at(logical, name, &head)?,
        None => false,
    };
    Ok(Removed {
        bytes,
        branch_deleted,
    })
}

const OCCUPIED_ENTRIES: &[&str] = &[
    "locked",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    "index.lock",
    "HEAD.lock",
];

// Git's non-force cleanup is not a mount boundary. In particular a bind
// mount can have the same device number, so check this namespace's mount table.
fn no_submounts(path: &Path) -> CoreResult<()> {
    let info = fs::read("/proc/self/mountinfo")
        .map_err(|_| CoreError::Refused("worktree_mount_unobservable"))?;
    if info.is_empty() {
        return refuse("worktree_mount_unobservable");
    }
    for line in info.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let encoded = line
            .split(|b| *b == b' ')
            .nth(4)
            .ok_or(CoreError::Refused("worktree_mount_unobservable"))?;
        let mut decoded = Vec::new();
        let mut bytes = encoded.iter().copied();
        while let Some(b) = bytes.next() {
            if b == b'\\' {
                let mut n = 0u16;
                for _ in 0..3 {
                    let v = bytes
                        .next()
                        .filter(|v| (b'0'..=b'7').contains(v))
                        .ok_or(CoreError::Refused("worktree_mount_unobservable"))?;
                    n = n * 8 + u16::from(v - b'0');
                }
                decoded.push(
                    u8::try_from(n)
                        .map_err(|_| CoreError::Refused("worktree_mount_unobservable"))?,
                );
            } else {
                decoded.push(b);
            }
        }
        if Path::new(std::ffi::OsStr::from_bytes(&decoded)).starts_with(path) {
            return refuse("worktree_occupied");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_ok(root: &Path, args: &[&str]) {
        checked(git(root).args(args)).unwrap();
    }

    #[test]
    fn existing_worktree_start_reconciles_a_ref_advance_and_late_occupation() {
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "cortex-existing-checkout-race-{}",
            uuid::Uuid::new_v4().simple()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&scratch.0)
            .unwrap();
        let root = scratch.0.join("repo");
        let worktrees = scratch.0.join("worktrees");
        fs::create_dir(&root).unwrap();
        git_ok(&root, &["init", "-b", "main"]);
        fs::write(root.join("file"), "first").unwrap();
        git_ok(&root, &["add", "file"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "first",
            ],
        );
        git_ok(&root, &["branch", "dev"]);
        fs::write(root.join("file"), "second").unwrap();
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-am",
                "second",
            ],
        );
        let advanced = line(&root, &["rev-parse", "HEAD"]).unwrap();

        let plan = plan_existing(&root, &worktrees, "p", "draft", "Selected task", "dev").unwrap();
        plan.check_selected_branch(&root).unwrap();
        git_ok(
            &root,
            &["update-ref", "refs/heads/dev", &advanced, &plan.base_sha],
        );
        assert_eq!(
            plan.provision_prechecked(&root, true).unwrap_err().code(),
            "worktree_branch_unavailable"
        );
        assert!(!plan.path.exists());
        assert!(!worktree_registered_at(&root, &plan.path).unwrap());
        assert_eq!(exact_local_head(&root, "dev").unwrap(), advanced);
        assert_eq!(
            line(&root, &["symbolic-ref", "HEAD"]).unwrap(),
            "refs/heads/main"
        );

        let plan = plan_existing(&root, &worktrees, "p", "draft", "Selected task", "dev").unwrap();
        plan.check_selected_branch(&root).unwrap();
        let occupied = scratch.0.join("occupied");
        git_ok(
            &root,
            &["worktree", "add", "--", occupied.to_str().unwrap(), "dev"],
        );
        fs::write(occupied.join("file"), "owner change").unwrap();
        assert_eq!(
            plan.provision_prechecked(&root, true).unwrap_err().code(),
            "worktree_branch_occupied"
        );
        assert!(!plan.path.exists());
        assert!(!worktree_registered_at(&root, &plan.path).unwrap());
        assert_eq!(exact_local_head(&root, "dev").unwrap(), advanced);
        assert_eq!(
            fs::read_to_string(occupied.join("file")).unwrap(),
            "owner change"
        );
        assert_eq!(
            line(&occupied, &["symbolic-ref", "HEAD"]).unwrap(),
            "refs/heads/dev"
        );
    }
}

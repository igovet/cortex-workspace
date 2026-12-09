//! Bounded Git transport for a witnessed assignment checkout. No index or branch
//! changes on the target. The caller owns its runtime integration reservation.
use super::{checked, git, line, neutralize_filters, run};
use crate::{digest, error::refuse, store::owner_file_leases::RelativePath, CoreError, CoreResult};
use std::{
    collections::BTreeMap,
    ffi::CStr,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    process::Stdio,
};

type Files = BTreeMap<String, (u32, String)>;
pub(in crate::workspace) const MAX_FILES: usize = 64;

pub(in crate::workspace) struct Transfer {
    patch: Vec<u8>,
    files: Files,
    original: Files,
}

/// Digests of the three real inputs to the merge. Conflict markers are never
/// copied back to either working tree.
#[derive(serde::Serialize)]
pub(in crate::workspace) struct ConflictFile {
    pub(in crate::workspace) path: String,
    base_sha256: String,
    target_sha256: String,
    source_sha256: String,
}

impl Transfer {
    /// Only ordinary tracked files qualify in this transport. Scope and path
    /// safety are checked again before the runtime accepts the applied result.
    pub(in crate::workspace) fn observe(root: &Path, base: &str) -> CoreResult<Self> {
        if Path::new(&line(root, &["rev-parse", "--show-toplevel"])?) != root
            || line(root, &["rev-parse", "--verify", "HEAD^{commit}"])? != base
        {
            return refuse("assignment_worktree_conflict");
        }
        let mut cmd = git(root);
        neutralize_filters(root, &mut cmd)?;
        let untracked = checked(cmd.args(["ls-files", "--others", "--exclude-standard", "-z"]))?;
        if !untracked.is_empty() {
            return refuse("assignment_worktree_untracked_files");
        }
        let raw = diff(root, &["--raw", "-z"])?;
        let patch = diff(
            root,
            &[
                "--binary",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
        )?;
        let mut entries = raw.split(|byte| *byte == 0).peekable();
        let mut files = Files::new();
        let mut original = Files::new();
        while let Some(header) = entries.next() {
            if header.is_empty() && entries.peek().is_none() {
                break;
            }
            let header = std::str::from_utf8(header)
                .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
            let fields = header.split_whitespace().collect::<Vec<_>>();
            if fields.len() != 5
                || fields[4] != "M"
                || !matches!(fields[0], ":100644" | ":100755")
                || !matches!(fields[1], "100644" | "100755")
                || files.len() >= MAX_FILES
            {
                return refuse("assignment_worktree_unsupported_patch");
            }
            let raw_path = entries
                .next()
                .and_then(|p| std::str::from_utf8(p).ok())
                .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?;
            RelativePath::new(raw_path)?;
            if Path::new(raw_path).components().any(|part| {
                matches!(
                    part.as_os_str().to_str(),
                    Some(".gitattributes" | ".gitmodules" | ".gitignore")
                )
            }) {
                return refuse("assignment_worktree_unsupported_patch");
            }
            files.insert(raw_path.into(), regular_file(root, raw_path)?);
            let before =
                checked(git(root).args(["cat-file", "blob", &format!("{base}:{raw_path}")]))?;
            let executable = if fields[0] == ":100755" { 0o111 } else { 0 };
            original.insert(raw_path.into(), (executable, digest(&before)));
        }
        if files.is_empty() != patch.is_empty() {
            return refuse("assignment_worktree_unobserved");
        }
        Ok(Self {
            patch,
            files,
            original,
        })
    }

    pub(in crate::workspace) fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    pub(in crate::workspace) fn digest(&self) -> String {
        digest(&self.patch)
    }

    pub(in crate::workspace) fn path_hashes_after(
        &self,
        source: &Self,
    ) -> BTreeMap<String, String> {
        source
            .original
            .iter()
            .map(|(path, original)| {
                (
                    path.clone(),
                    self.files.get(path).unwrap_or(original).1.clone(),
                )
            })
            .collect()
    }

    pub(in crate::workspace) fn fingerprints(&self) -> &BTreeMap<String, (u32, String)> {
        &self.files
    }

    pub(in crate::workspace) fn preserves_base_mode(&self, path: &str) -> bool {
        self.files
            .get(path)
            .zip(self.original.get(path))
            .is_some_and(|(current, base)| current.0 == base.0)
    }

    pub(in crate::workspace) fn check(&self, target: &Path) -> CoreResult<()> {
        self.apply(target, true)
    }

    pub(in crate::workspace) fn apply_to(&self, target: &Path) -> CoreResult<()> {
        self.apply(target, false)
    }

    pub(in crate::workspace) fn count(&self) -> usize {
        self.files.len()
    }

    /// Prepare all merged bytes before either checkout is changed. The caller
    /// must bind the target observation to its own recorded integration history.
    pub(in crate::workspace) fn prepare_merge(
        &self,
        target: &Path,
        source: &Path,
        base: &str,
        before: &Self,
        resolutions: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> CoreResult<Result<Self, Vec<ConflictFile>>> {
        let mut patch = Vec::new();
        let mut files = Files::new();
        let mut original = Files::new();
        let mut conflicts = Vec::new();
        let mut reached_resolutions = 0;
        for (path, expected_source) in &self.files {
            let expected_base = &self.original[path];
            let expected_target = before.files.get(path).unwrap_or(expected_base);
            let (mode, current) = read_regular_file(target, path)?;
            let (source_mode, incoming) = read_regular_file(source, path)?;
            if &(mode, digest(&current)) != expected_target
                || &(source_mode, digest(&incoming)) != expected_source
            {
                return refuse("assignment_worktree_conflict");
            }
            if expected_target == expected_base {
                let single = file_patch(source, path)?;
                if single.is_empty() || patch.len() + single.len() > 4 * 1024 * 1024 {
                    return refuse("assignment_worktree_unsupported_patch");
                }
                patch.extend(single);
                files.insert(path.clone(), expected_source.clone());
                original.insert(path.clone(), expected_base.clone());
                continue;
            }
            if source_mode != expected_base.0 || mode != expected_base.0 {
                return refuse("assignment_worktree_conflict");
            }
            let base_text =
                checked(git(target).args(["cat-file", "blob", &format!("{base}:{path}")]))?;
            if digest(&base_text) != expected_base.1 {
                return refuse("assignment_worktree_conflict");
            }
            let merged = match merge_text(target, &current, &base_text, &incoming)? {
                Some(text) => text,
                None => match resolutions
                    .and_then(|resolved| resolved.get(path))
                    .and_then(serde_json::Value::as_str)
                {
                    Some(text) => {
                        reached_resolutions += 1;
                        text.as_bytes().to_vec()
                    }
                    None => {
                        conflicts.push(ConflictFile {
                            path: path.clone(),
                            base_sha256: expected_base.1.clone(),
                            target_sha256: expected_target.1.clone(),
                            source_sha256: expected_source.1.clone(),
                        });
                        continue;
                    }
                },
            };
            let current = mergeable_text(&current)?;
            let merged = mergeable_text(&merged)?;
            if current == merged {
                continue;
            }
            append_patch(&mut patch, target, path, merged)?;
            if regular_file(target, path)? != *expected_target {
                return refuse("assignment_worktree_conflict");
            }
            files.insert(path.clone(), (mode, digest(merged.as_bytes())));
            original.insert(path.clone(), expected_target.clone());
        }
        if !conflicts.is_empty() {
            return Ok(Err(conflicts));
        }
        if resolutions.is_some_and(|resolved| resolved.len() != reached_resolutions) {
            return refuse("assignment_worktree_conflict_changed");
        }
        Ok(Ok(Self {
            patch,
            files,
            original,
        }))
    }

    pub(in crate::workspace) fn has_overlap(&self, before: &Self) -> bool {
        self.paths().any(|path| before.files.contains_key(path))
    }

    pub(in crate::workspace) fn matches_combined(
        &self,
        before: &Self,
        effect: &Self,
        source: &Self,
    ) -> bool {
        let mut expected = before.files.clone();
        for (path, file) in &effect.files {
            if source.original.get(path) == Some(file) {
                expected.remove(path);
            } else {
                expected.insert(path.clone(), file.clone());
            }
        }
        self.files == expected
    }

    pub(in crate::workspace) fn can_combine(&self, other: &Self) -> bool {
        self.count()
            + other
                .paths()
                .filter(|path| !self.files.contains_key(*path))
                .count()
            <= MAX_FILES
            && self.patch.len() + other.patch.len() <= 4 * 1024 * 1024
    }

    fn apply(&self, target: &Path, check: bool) -> CoreResult<()> {
        if self.patch.is_empty() {
            return Ok(());
        }
        for (path, before) in &self.original {
            if regular_file(target, path).ok().as_ref() != Some(before) {
                return refuse("assignment_worktree_conflict");
            }
        }
        // Anonymous input keeps the patch out of the project tree and avoids
        // blocking IPC while Git's deadline is running.
        let input = anonymous_input(c"cortex-assignment-patch", &self.patch)?;
        let mut cmd = git(target);
        neutralize_filters(target, &mut cmd)?;
        cmd.args(["apply", "--whitespace=nowarn"]);
        if check {
            cmd.arg("--check");
        }
        let result = run(cmd.arg("-").stdin(Stdio::from(input)))?;
        if !result.status.success() {
            return refuse(if check {
                "assignment_worktree_conflict"
            } else {
                "assignment_worktree_outcome_unknown"
            });
        }
        Ok(())
    }
}

/// Read only a concrete version that still has the digest recorded at conflict
/// detection. The caller authenticates the resolver and checkout witness first.
pub(in crate::workspace) fn conflict_version(
    root: &Path,
    path: &str,
    base: Option<&str>,
    expected: &str,
) -> CoreResult<String> {
    let bytes = match base {
        Some(base) => checked(git(root).args(["cat-file", "blob", &format!("{base}:{path}")]))?,
        None => read_regular_file(root, path)?.1,
    };
    if digest(&bytes) != expected {
        return refuse("assignment_worktree_conflict_changed");
    }
    Ok(mergeable_text(&bytes)?.to_owned())
}

pub(in crate::workspace) fn shared_merge_available(root: &Path, paths: &[String]) -> bool {
    if paths.is_empty() {
        return true;
    }
    let sample = b"shared checkout text\n";
    merge_text(root, sample, sample, sample).is_ok_and(|merged| merged.as_deref() == Some(sample))
        && paths.iter().all(|path| {
            read_regular_file(root, path).is_ok_and(|(_, bytes)| mergeable_text(&bytes).is_ok())
        })
}

fn mergeable_text(bytes: &[u8]) -> CoreResult<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .ok_or(CoreError::Refused("assignment_worktree_conflict"))
}

fn merge_text(
    root: &Path,
    current: &[u8],
    base: &[u8],
    incoming: &[u8],
) -> CoreResult<Option<Vec<u8>>> {
    let inputs = [current, base, incoming];
    let mut files = Vec::new();
    for bytes in inputs {
        mergeable_text(bytes)?;
        files.push(anonymous_input(c"cortex-assignment-merge", bytes)?);
    }
    // Git opens the parent's anonymous files read-only. No file descriptors
    // are inherited by the process and no conflict markers enter either tree.
    let paths = files
        .iter()
        .map(|file| format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()));
    let merged = run(git(root).args(["merge-file", "-p", "--"]).args(paths))?;
    match merged.status.code() {
        Some(0) => Ok(Some(merged.stdout)),
        Some(1..=127) => Ok(None),
        _ => refuse("assignment_worktree_patch_unavailable"),
    }
}

fn anonymous_input(name: &CStr, bytes: &[u8]) -> CoreResult<File> {
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return refuse("assignment_worktree_patch_unavailable");
    }
    let mut input = unsafe { File::from_raw_fd(fd) };
    input.write_all(bytes)?;
    input.rewind()?;
    Ok(input)
}

fn append_patch(out: &mut Vec<u8>, root: &Path, path: &str, merged: &str) -> CoreResult<()> {
    use std::fmt::Write as _;
    let quoted = |prefix| {
        let mut value = format!("\"{prefix}/");
        for byte in path.bytes() {
            write!(value, "\\{byte:03o}").expect("write to string");
        }
        value.push('"');
        value
    };
    let input = anonymous_input(c"cortex-assignment-merged-file", merged.as_bytes())?;
    // The target bytes were already verified. Ask Git for the actual changed
    // hunks so a sparse edit needs no full-file patch, even for large inputs.
    let raw = run(git(root)
        .args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--text",
            "--unified=3",
            "--inter-hunk-context=0",
            "--",
            &format!("./{path}"),
            "-",
        ])
        .stdin(Stdio::from(input)))?;
    if raw.status.code() != Some(1) {
        return refuse("assignment_worktree_conflict");
    }
    let hunk_start = raw
        .stdout
        .windows(4)
        .position(|prefix| prefix == b"\n@@ ")
        .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?
        + 1;
    writeln!(out, "--- {}\n+++ {}", quoted("a"), quoted("b"))?;
    out.extend_from_slice(&raw.stdout[hunk_start..]);
    if out.len() > 4 * 1024 * 1024 {
        return refuse("assignment_worktree_unsupported_patch");
    }
    Ok(())
}

fn regular_file(root: &Path, relative: &str) -> CoreResult<(u32, String)> {
    let (mode, bytes) = read_regular_file(root, relative)?;
    Ok((mode, digest(&bytes)))
}

fn read_regular_file(root: &Path, relative: &str) -> CoreResult<(u32, Vec<u8>)> {
    let path = root.join(relative);
    if path.canonicalize()? != path {
        return refuse("assignment_worktree_unobserved");
    }
    let info = fs::symlink_metadata(&path)?;
    if !info.is_file() || info.nlink() != 1 || info.len() > 4 * 1024 * 1024 {
        return refuse("assignment_worktree_unsupported_patch");
    }
    let mut bytes = Vec::new();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let opened = file.metadata()?;
    file.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if (opened.dev(), opened.ino(), opened.len()) != (info.dev(), info.ino(), info.len())
        || bytes.len() as u64 != info.len()
    {
        return refuse("assignment_worktree_unobserved");
    }
    Ok((info.permissions().mode() & 0o111, bytes))
}

fn file_patch(root: &Path, path: &str) -> CoreResult<Vec<u8>> {
    let mut cmd = git(root);
    neutralize_filters(root, &mut cmd)?;
    checked(cmd.args([
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--binary",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "HEAD",
        "--",
        path,
    ]))
}

fn diff(root: &Path, flags: &[&str]) -> CoreResult<Vec<u8>> {
    let mut cmd = git(root);
    neutralize_filters(root, &mut cmd)?;
    checked(
        cmd.args(["diff", "--no-ext-diff", "--no-textconv", "--no-renames"])
            .args(flags)
            .args(["HEAD", "--"]),
    )
}

pub(in crate::workspace) fn clean_target_index(root: &Path) -> CoreResult<bool> {
    let mut cmd = git(root);
    neutralize_filters(root, &mut cmd)?;
    let output = run(cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--quiet",
        "--cached",
        "HEAD",
        "--",
    ]))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => refuse("assignment_worktree_unobserved"),
    }
}

pub(in crate::workspace) fn index_tracks(root: &Path, paths: &[String]) -> CoreResult<bool> {
    let output = run(git(root)
        .arg("--literal-pathspecs")
        .args(["ls-files", "--error-unmatch", "-z", "--"])
        .args(paths))?;
    if !output.status.success() {
        return Ok(false);
    }
    let observed: std::collections::BTreeSet<_> = output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    Ok(observed == paths.iter().map(|p| p.as_bytes()).collect())
}

//! Bounded Git transport for a witnessed assignment checkout. No index or branch
//! changes on the target. The caller owns its runtime integration reservation.
use super::{checked, git, line, neutralize_filters, run};
use crate::{digest, error::refuse, store::owner_file_leases::RelativePath, CoreError, CoreResult};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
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

pub(in crate::workspace) type Fingerprint = (u32, String);
type Files = BTreeMap<String, Fingerprint>;
pub(in crate::workspace) const MAX_FILES: usize = 64;

pub(in crate::workspace) struct Transfer {
    patch: Vec<u8>,
    files: Files,
    original: Files,
    deleted: BTreeSet<String>,
    streamed_patch: Option<(File, Sha256)>,
}

/// Digests of the three real inputs to the merge. Conflict markers are never
/// copied back to either working tree.
#[derive(serde::Serialize)]
pub(in crate::workspace) struct ConflictFile {
    pub(in crate::workspace) path: String,
    pub(in crate::workspace) base_sha256: String,
    pub(in crate::workspace) target_sha256: String,
    pub(in crate::workspace) source_sha256: String,
}

impl Transfer {
    pub(in crate::workspace) fn empty() -> Self {
        Self {
            patch: Vec::new(),
            files: Files::new(),
            original: Files::new(),
            deleted: BTreeSet::new(),
            streamed_patch: None,
        }
    }

    pub(in crate::workspace) fn append_exact(
        &mut self,
        target: &Path,
        path: &str,
        before: Option<&Fingerprint>,
        output: Fingerprint,
        bytes: &[u8],
    ) -> CoreResult<()> {
        if before == Some(&output) {
            return Ok(());
        }
        if let Some(before) = before {
            self.original.insert(path.into(), before.clone());
        }
        if let Ok(text) = mergeable_text(bytes) {
            if let Some(before) = before {
                if git_file_mode(before.0) != git_file_mode(output.0) {
                    let from = quoted_path("a", path);
                    let to = quoted_path("b", path);
                    writeln!(self.patch, "diff --git {from} {to}")?;
                    append_mode_change(&mut self.patch, before.0, output.0)?;
                }
                if before.1 != output.1 {
                    append_patch(&mut self.patch, target, path, text)?;
                }
            } else {
                let from = quoted_path("a", path);
                let to = quoted_path("b", path);
                let mode = git_file_mode(output.0);
                writeln!(self.patch, "diff --git {from} {to}\nnew file mode {mode}")?;
                if !text.is_empty() {
                    let lines = text.split_inclusive('\n').count();
                    writeln!(self.patch, "--- /dev/null\n+++ {to}\n@@ -0,0 +1,{lines} @@")?;
                    for line in text.split_inclusive('\n') {
                        write!(self.patch, "+{line}")?;
                        if !line.ends_with('\n') {
                            self.patch
                                .extend_from_slice(b"\n\\ No newline at end of file\n");
                        }
                    }
                }
            }
        } else if let Some(before) = before.filter(|before| before.1 == output.1) {
            if git_file_mode(before.0) != git_file_mode(output.0) {
                let from = quoted_path("a", path);
                let to = quoted_path("b", path);
                writeln!(self.patch, "diff --git {from} {to}")?;
                append_mode_change(&mut self.patch, before.0, output.0)?;
            }
        } else {
            append_binary_patch(
                &mut self.patch,
                target,
                path,
                before.map(|version| version.0),
                output.0,
                bytes,
            )?;
        }
        self.spool_patch()?;
        self.files.insert(path.into(), output);
        Ok(())
    }

    fn spool_patch(&mut self) -> CoreResult<()> {
        if self.patch.is_empty() {
            return Ok(());
        }
        if self.streamed_patch.is_none() {
            self.streamed_patch = Some((
                anonymous_input(c"cortex-assignment-patch", &[])?,
                Sha256::new(),
            ));
        }
        let (file, hash) = self.streamed_patch.as_mut().expect("patch spool opened");
        file.write_all(&self.patch)?;
        hash.update(&self.patch);
        self.patch.clear();
        Ok(())
    }

    pub(in crate::workspace) fn append_removal(
        &mut self,
        target: &Path,
        path: &str,
        before: &Fingerprint,
    ) -> CoreResult<()> {
        let mut cmd = git(target);
        neutralize_filters(target, &mut cmd)?;
        let diff = run(cmd.args([
            "diff",
            "--no-index",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            &format!("./{path}"),
            "/dev/null",
        ]))?;
        let end = diff
            .stdout
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or(CoreError::Refused("assignment_worktree_unsupported_patch"))?;
        let (header, body) = (&diff.stdout[..end], &diff.stdout[end + 1..]);
        if diff.status.code() != Some(1) || !header.starts_with(b"diff --git ") {
            return refuse("assignment_worktree_unsupported_patch");
        }
        let from = quoted_path("a", path);
        let to = quoted_path("b", path);
        writeln!(self.patch, "diff --git {from} {to}")?;
        if let Some(start) = body.windows(5).position(|prefix| prefix == b"\n--- ") {
            let hunks = body[start..]
                .windows(4)
                .position(|prefix| prefix == b"\n@@ ")
                .ok_or(CoreError::Refused("assignment_worktree_unsupported_patch"))?;
            self.patch.extend_from_slice(&body[..start + 1]);
            write!(self.patch, "--- {from}\n+++ /dev/null")?;
            self.patch.extend_from_slice(&body[start + hunks..]);
        } else {
            // Binary and empty files have no text file headers.
            self.patch.extend_from_slice(body);
        }
        self.spool_patch()?;
        self.original.insert(path.into(), before.clone());
        self.deleted.insert(path.into());
        Ok(())
    }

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
            deleted: BTreeSet::new(),
            streamed_patch: None,
        })
    }

    pub(in crate::workspace) fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    pub(in crate::workspace) fn digest(&self) -> String {
        self.streamed_patch.as_ref().map_or_else(
            || digest(&self.patch),
            |(_, hash)| format!("{:x}", hash.clone().finalize()),
        )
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
            deleted: BTreeSet::new(),
            streamed_patch: None,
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
        if self.patch.is_empty() && self.streamed_patch.is_none() {
            return Ok(());
        }
        for path in self.files.keys().chain(self.deleted.iter()) {
            if super::ordinary::version(target, path)?.as_ref() != self.original.get(path) {
                return refuse("assignment_worktree_conflict");
            }
        }
        // Anonymous input keeps the patch out of the project tree and avoids
        // blocking IPC while Git's deadline is running.
        let input = match &self.streamed_patch {
            Some((patch, _)) => {
                let mut input = patch.try_clone()?;
                input.rewind()?;
                input
            }
            None => anonymous_input(c"cortex-assignment-patch", &self.patch)?,
        };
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

pub(super) fn merge_text(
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

fn quoted_path(prefix: &str, path: &str) -> String {
    use std::fmt::Write as _;
    let mut value = format!("\"{prefix}/");
    for byte in path.bytes() {
        write!(value, "\\{byte:03o}").expect("write to string");
    }
    value.push('"');
    value
}

fn append_patch(out: &mut Vec<u8>, root: &Path, path: &str, merged: &str) -> CoreResult<()> {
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
    writeln!(
        out,
        "--- {}\n+++ {}",
        quoted_path("a", path),
        quoted_path("b", path)
    )?;
    out.extend_from_slice(&raw.stdout[hunk_start..]);
    if out.len() > 4 * 1024 * 1024 {
        return refuse("assignment_worktree_unsupported_patch");
    }
    Ok(())
}

fn git_file_mode(mode: u32) -> &'static str {
    if mode & 0o100 == 0 {
        "100644"
    } else {
        "100755"
    }
}

fn append_mode_change(out: &mut Vec<u8>, before: u32, after: u32) -> CoreResult<()> {
    writeln!(
        out,
        "old mode {}\nnew mode {}",
        git_file_mode(before),
        git_file_mode(after)
    )?;
    Ok(())
}

fn append_binary_patch(
    out: &mut Vec<u8>,
    root: &Path,
    path: &str,
    before_mode: Option<u32>,
    mode: u32,
    bytes: &[u8],
) -> CoreResult<()> {
    let exists = before_mode.is_some();
    let from = if exists {
        format!("./{path}")
    } else {
        "/dev/null".into()
    };
    let input = anonymous_input(c"cortex-assignment-binary-file", bytes)?;
    let raw = run(git(root)
        .args([
            "diff",
            "--no-index",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            &from,
            "-",
        ])
        .stdin(Stdio::from(input)))?;
    if raw.status.code() != Some(1) {
        return refuse("assignment_worktree_unobserved");
    }
    let old_name = quoted_path("a", path);
    let new_name = quoted_path("b", path);
    let old_mode = before_mode.map(git_file_mode);
    let new_mode = git_file_mode(mode);
    writeln!(out, "diff --git {old_name} {new_name}")?;
    match before_mode {
        None => writeln!(out, "new file mode {new_mode}")?,
        Some(before) if old_mode != Some(new_mode) => append_mode_change(out, before, mode)?,
        Some(_) => {}
    }
    if let Some(start) = raw
        .stdout
        .windows(17)
        .position(|prefix| prefix == b"\nGIT binary patch")
    {
        // Git's stdin diff uses an all-zero object ID even for existing
        // contents. Supply the actual object identity without storing an object.
        let input = anonymous_input(c"cortex-assignment-binary-hash", bytes)?;
        let new = checked(
            git(root)
                .args(["hash-object", "--stdin"])
                .stdin(Stdio::from(input)),
        )?;
        let new = std::str::from_utf8(&new)
            .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?
            .trim_end();
        if !matches!(new.len(), 40 | 64) || !new.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return refuse("assignment_worktree_unobserved");
        }
        let old = if exists {
            let line = raw.stdout[..start]
                .split(|byte| *byte == b'\n')
                .find_map(|line| line.strip_prefix(b"index "))
                .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?;
            let old = line
                .get(..new.len())
                .filter(|old| old.iter().all(u8::is_ascii_hexdigit))
                .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?;
            std::str::from_utf8(old)
                .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?
                .to_owned()
        } else {
            "0".repeat(new.len())
        };
        write!(out, "index {old}..{new}")?;
        if old_mode == Some(new_mode) {
            write!(out, " {new_mode}")?;
        }
        writeln!(out)?;
        out.extend_from_slice(&raw.stdout[start + 1..]);
    } else {
        // Git can classify non-UTF-8 bytes with no NUL as text. Use its
        // unmodified byte hunks in that case.
        let start = raw
            .stdout
            .windows(4)
            .position(|prefix| prefix == b"\n@@ ")
            .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?
            + 1;
        writeln!(
            out,
            "--- {}\n+++ {new_name}",
            if exists {
                old_name.as_str()
            } else {
                "/dev/null"
            }
        )?;
        out.extend_from_slice(&raw.stdout[start..]);
    }
    Ok(())
}

pub(super) fn regular_file(root: &Path, relative: &str) -> CoreResult<(u32, String)> {
    let (mode, bytes) = read_regular_file(root, relative)?;
    Ok((mode, digest(&bytes)))
}

pub(super) fn read_regular_file(root: &Path, relative: &str) -> CoreResult<(u32, Vec<u8>)> {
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

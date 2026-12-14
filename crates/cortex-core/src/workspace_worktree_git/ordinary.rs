//! Exact file custody for independent tasks sharing a dirty project checkout.
use super::integration::{self, Fingerprint, Transfer};
use super::{checked, git, line, neutralize_filters, run};
use crate::{digest, error::refuse, store::owner_file_leases::RelativePath, CoreError, CoreResult};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io::{BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(in crate::workspace) type Baseline = BTreeMap<String, Option<Fingerprint>>;

// Raw text is retained only for an actual supported three-way transfer, which
// already has this per-file bound. Larger baseline files can still be copied.
const MAX_MERGE_TEXT_BYTES: u64 = 4 * 1024 * 1024;

pub(in crate::workspace) fn supported_scope(scope: &[String]) -> bool {
    !scope.is_empty()
        && scope
            .iter()
            .all(|path| path == "." || RelativePath::new(path).is_ok())
}

fn covered(scope: &[String], path: &str) -> bool {
    scope
        .iter()
        .any(|entry| crate::scheduler::policy::scope_covers(entry, path))
}

fn safe(root: &Path, path: &str, review: bool) -> CoreResult<()> {
    RelativePath::new(path)?;
    let mut prefix = root.to_path_buf();
    for part in Path::new(path).components() {
        if !review
            && matches!(
                part.as_os_str().to_str(),
                Some(".gitattributes" | ".gitmodules" | ".gitignore")
            )
        {
            return refuse("assignment_worktree_unsupported_patch");
        }
        prefix.push(part);
        match prefix.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() => {
                return refuse("assignment_worktree_unobserved");
            }
            Ok(meta) if meta.is_dir() => match prefix.join(".git").symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return refuse("assignment_worktree_unsupported_patch"),
            },
            Ok(meta) if meta.is_file() => {
                if prefix != root.join(path) {
                    return refuse("assignment_worktree_unobserved");
                }
            }
            Ok(_) => return refuse("assignment_worktree_unobserved"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(in crate::workspace) fn require_head(root: &Path, head: &str) -> CoreResult<()> {
    if Path::new(&line(root, &["rev-parse", "--show-toplevel"])?) != root
        || line(root, &["rev-parse", "--verify", "HEAD^{commit}"])? != head
    {
        return refuse("assignment_worktree_conflict");
    }
    Ok(())
}

/// Preserve the branch selection even when two refs point to the same commit.
pub(in crate::workspace) fn documented_ref(root: &Path) -> CoreResult<String> {
    let output = run(git(root).args(["symbolic-ref", "--quiet", "HEAD"]))?;
    match output.status.code() {
        Some(0) => {
            let reference = std::str::from_utf8(&output.stdout)
                .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?
                .trim_end_matches('\n');
            if reference.starts_with("refs/heads/") && !reference.contains(['\n', '\r']) {
                return Ok(reference.to_owned());
            }
            refuse("assignment_worktree_unobserved")
        }
        Some(1) if output.stdout.is_empty() => Ok("HEAD".to_owned()),
        _ => refuse("assignment_worktree_unobserved"),
    }
}

pub(in crate::workspace) fn require_target(
    root: &Path,
    head: &str,
    reference: Option<&str>,
) -> CoreResult<()> {
    require_head(root, head)?;
    if Some(documented_ref(root)?.as_str()) != reference {
        return refuse("assignment_worktree_conflict");
    }
    Ok(())
}

/// The destination branch can advance while a copy works: a serialized sprint
/// member, the owner or another task commits to it. The copy still transfers
/// onto the same branch when the tip descends from the copy's base. The caller
/// checks every transferred path against its retained original, or against its
/// version committed at this tip, so a commit to other files is no conflict.
pub(in crate::workspace) fn integration_head(
    root: &Path,
    base: &str,
    reference: Option<&str>,
) -> CoreResult<String> {
    let head = line(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    require_target(root, &head, reference)?;
    if head != base
        && !run(git(root).args(["merge-base", "--is-ancestor", base, &head]))?
            .status
            .success()
    {
        return refuse("assignment_worktree_conflict");
    }
    Ok(head)
}

/// Stream Git inventories without the generic byte limit used for ordinary
/// command output. Only a single valid path record is buffered at a time.
fn records(cmd: &mut Command, mut accept: impl FnMut(&[u8]) -> CoreResult<()>) -> CoreResult<()> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|_| CoreError::Refused("worktree_git_unavailable"))?;
    let mut pipe = child.stdout.take().expect("stdout is piped");
    let result = (|| {
        let mut buf = [0; 65536];
        let mut record = Vec::new();
        loop {
            let count = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            let mut parts = buf[..count].split(|byte| *byte == 0).peekable();
            while let Some(part) = parts.next() {
                if record.len() + part.len() > 8192 {
                    return refuse("assignment_worktree_unobserved");
                }
                record.extend_from_slice(part);
                if parts.peek().is_some() {
                    if record.is_empty() {
                        return refuse("assignment_worktree_unobserved");
                    }
                    accept(&record)?;
                    record.clear();
                }
            }
        }
        if !record.is_empty() {
            return refuse("assignment_worktree_unobserved");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    refuse("worktree_git_failed")
                };
            }
            if Instant::now() >= deadline {
                return refuse("worktree_git_timeout");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    })();
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        // Only this private Git command and any builtin subprocess.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    result
}

fn inventory(
    root: &Path,
    scope: &[String],
    mut visit: impl FnMut(&str) -> CoreResult<()>,
) -> CoreResult<()> {
    let project = [".".to_owned()];
    let mut accept = |raw: &[u8]| {
        let path = std::str::from_utf8(raw)
            .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
        visit(path)
    };
    let mut changed = git(root);
    neutralize_filters(root, &mut changed)?;
    records(
        changed
            .args([
                "--literal-pathspecs",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                "HEAD",
                "--",
            ])
            .args(&project),
        &mut accept,
    )?;
    records(
        git(root)
            .args([
                "--literal-pathspecs",
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
            ])
            .args(&project),
        &mut accept,
    )?;
    ignored_inventory(root, scope, accept)
}

/// Read a bounded regular marker without following links or crossing mounts.
pub(in crate::workspace) fn retained_marker(
    root: &File,
    path: &str,
    limit: usize,
) -> CoreResult<Option<Vec<u8>>> {
    RelativePath::new(path)?;
    let handle = match open_relative(root, path, libc::O_PATH, 0) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR)
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    let initial = handle.metadata()?;
    if !initial.is_file() || initial.nlink() != 1 || initial.len() > limit as u64 {
        return Ok(None);
    }
    let file = match open_relative(root, path, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR)
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    if file_stamp(&file.metadata()?) != file_stamp(&initial) {
        return Ok(None);
    }
    let mut buffer = Vec::new();
    (&file).take(limit as u64 + 1).read_to_end(&mut buffer)?;
    if buffer.len() > limit || file_stamp(&file.metadata()?) != file_stamp(&initial) {
        return Ok(None);
    }
    Ok(Some(buffer))
}

/// Check whether a local entry exists without following a symlink.
pub(in crate::workspace) fn retained_entry(root: &File, path: &str) -> CoreResult<bool> {
    RelativePath::new(path)?;
    match open_relative(root, path, libc::O_PATH | libc::O_NOFOLLOW, 0) {
        Ok(file) => {
            let kind = file.metadata()?.file_type();
            Ok(kind.is_file() || kind.is_symlink())
        }
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR)
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// Check a cache tag without following links or crossing mounts.
pub(in crate::workspace) fn tagged_cache(root: &File, path: &str) -> CoreResult<bool> {
    const HEADER: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";
    Ok(retained_marker(root, path, 32 * 1024)?.is_some_and(|tag| tag.starts_with(HEADER)))
}

pub(in crate::workspace) fn ignored_link(root: &File, path: &str) -> CoreResult<Option<Vec<u8>>> {
    let descriptor = match open_relative(root, path, libc::O_PATH | libc::O_NOFOLLOW, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !descriptor.metadata()?.file_type().is_symlink() {
        return Ok(None);
    }
    let mut link = vec![0_u8; 4096];
    let len = unsafe {
        libc::readlinkat(
            descriptor.as_raw_fd(),
            c"".as_ptr(),
            link.as_mut_ptr().cast(),
            link.len(),
        )
    };
    if len < 0 || len as usize >= link.len() {
        return refuse("assignment_worktree_unobserved");
    }
    link.truncate(len as usize);
    Ok(Some(link))
}

/// Compare an already installed dependency without opening the referent of a link.
pub(in crate::workspace) fn identical_ignored(
    source: &Path,
    target: &Path,
    source_fd: &File,
    target_fd: &File,
    path: &str,
) -> CoreResult<bool> {
    if let Some(link) = ignored_link(source_fd, path)? {
        return Ok(ignored_link(target_fd, path)?.as_ref() == Some(&link));
    }
    if ignored_link(target_fd, path)?.is_some() {
        return Ok(false);
    }
    let (from, _) = observe_file(source, source_fd, path, None, false, true)?;
    let (to, _) = observe_file(target, target_fd, path, None, false, true)?;
    // Git and the ordinary transfer readback use the owner executable bit.
    Ok(
        matches!((from, to), (Some((from_mode, from_hash)), Some((to_mode, to_hash)))
        if from_mode & 0o100 == to_mode & 0o100 && from_hash == to_hash),
    )
}

/// Exact read-only fingerprint for an ignored regular file retained separately.
pub(in crate::workspace) fn ignored_version(
    root: &Path,
    path: &str,
) -> CoreResult<Option<Fingerprint>> {
    observe_file(root, &File::open(root)?, path, None, false, true).map(|(version, _)| version)
}

/// Copy one ignored regular file to the same path below `target`, creating missing
/// directories without following links, and return the copied fingerprint.
pub(in crate::workspace) fn copy_ignored(
    source: &Path,
    target: &Path,
    path: &str,
) -> CoreResult<Option<Fingerprint>> {
    let target_fd = File::open(target)?;
    observe_file(
        source,
        &File::open(source)?,
        path,
        Some((target, &target_fd)),
        false,
        true,
    )
    .map(|(version, _)| version)
}

/// A cancelled checkout can be retired only after accounting for ignored files
/// outside its assigned scope too. Stop at the first unretained path.
pub(in crate::workspace) fn require_retained_ignored(
    root: &Path,
    mut retained: impl FnMut(&str) -> CoreResult<bool>,
) -> CoreResult<()> {
    records(
        git(root).args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ]),
        |raw| {
            let path = std::str::from_utf8(raw)
                .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
            if !retained(path)? {
                return refuse("assignment_worktree_cancelled_changes");
            }
            Ok(())
        },
    )
}

/// Exact ignored inputs that need independent receipts before they can be
/// copied. A deleted path matching an ignore rule is not an existing input.
pub(in crate::workspace) fn ignored_review_inputs(
    root: &Path,
    scope: &[String],
    paths: &BTreeSet<String>,
) -> CoreResult<BTreeSet<String>> {
    let mut inputs = BTreeSet::new();
    let outside: Vec<_> = paths.iter().filter(|path| !covered(scope, path)).collect();
    for batch in outside.chunks(32) {
        records(
            git(root)
                .args([
                    "--literal-pathspecs",
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "-z",
                    "--",
                ])
                .args(batch),
            |raw| {
                if let Some(path) = batch.iter().copied().find(|path| path.as_bytes() == raw) {
                    inputs.insert(path.clone());
                    if inputs.len() > integration::MAX_FILES {
                        return refuse("review_worktree_unsupported_scope");
                    }
                }
                Ok(())
            },
        )?;
    }
    Ok(inputs)
}

// Include explicitly declared evidence paths even when Git ignores them.
fn ignored_inventory(
    root: &Path,
    scope: &[String],
    mut accept: impl FnMut(&[u8]) -> CoreResult<()>,
) -> CoreResult<()> {
    for pattern in scope {
        // A broad project glob inherits normal Git visibility. A pattern
        // rooted in a specifically selected ignored directory includes its
        // matching ignored evidence files.
        let relative = match pattern.find(['*', '?']) {
            Some(at) => match pattern[..at].rsplit_once('/') {
                Some((directory, _)) => directory,
                None => continue,
            },
            None if pattern != "." => pattern,
            None => continue,
        };
        let ignored = run(git(root).args(["check-ignore", "--quiet", "--", relative]))?;
        match ignored.status.code() {
            Some(1) => continue,
            Some(0) => {}
            _ => return refuse("assignment_worktree_unobserved"),
        }
        records(
            git(root).args([
                "--literal-pathspecs",
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
                "--",
                relative,
            ]),
            |raw| {
                let path = std::str::from_utf8(raw)
                    .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
                if crate::scheduler::policy::scope_covers(pattern, path) {
                    accept(raw)?;
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

fn visible_index(root: &Path, scope: &[String]) -> CoreResult<()> {
    records(
        git(root)
            .args(["--literal-pathspecs", "ls-files", "-v", "-z", "--"])
            .args(scope),
        |entry| {
            if !entry.starts_with(b"H ") {
                return refuse("assignment_worktree_unsupported_patch");
            }
            Ok(())
        },
    )
}

fn open_relative(root: &File, path: &str, flags: i32, mode: u64) -> std::io::Result<File> {
    let name = CString::new(path).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = mode;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            name.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn parent_for_copy(root: &File, path: &str, create: bool) -> CoreResult<Option<(File, CString)>> {
    let mut parent = root.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let name =
            CString::new(part).map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
        if parts.peek().is_none() {
            return Ok(Some((parent, name)));
        }
        match open_relative(&parent, part, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Ok(child) => parent = child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
                if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error.into());
                    }
                }
                parent = open_relative(&parent, part, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    refuse("assignment_worktree_unobserved")
}

fn file_stamp(info: &fs::Metadata) -> (u64, u64, u64, u32, i64, i64, i64, i64) {
    (
        info.dev(),
        info.ino(),
        info.len(),
        info.mode(),
        info.mtime(),
        info.mtime_nsec(),
        info.ctime(),
        info.ctime_nsec(),
    )
}

fn observe_file(
    root: &Path,
    root_fd: &File,
    path: &str,
    overlay: Option<(&Path, &File)>,
    retain: bool,
    review: bool,
) -> CoreResult<(Option<Fingerprint>, Option<String>)> {
    observe_bounded(root, root_fd, path, overlay, retain, review, u64::MAX)
}

/// Receipt-only supplements are rehashed during result admission. Bound that
/// work independently of the size of the rest of the checkout.
pub(in crate::workspace) fn exact_review_input(
    root: &Path,
    path: &str,
    destination: Option<&Path>,
) -> CoreResult<Option<Fingerprint>> {
    let output = destination.map(File::open).transpose()?;
    observe_bounded(
        root,
        &File::open(root)?,
        path,
        destination.zip(output.as_ref()),
        false,
        true,
        256 * 1024,
    )
    .map(|(version, _)| version)
}

fn observe_bounded(
    root: &Path,
    root_fd: &File,
    path: &str,
    overlay: Option<(&Path, &File)>,
    retain: bool,
    review: bool,
    limit: u64,
) -> CoreResult<(Option<Fingerprint>, Option<String>)> {
    safe(root, path, review)?;
    let mut input = match open_relative(root_fd, path, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some((destination, dest_fd)) = overlay {
                safe(destination, path, review)?;
                if let Some((parent, name)) = parent_for_copy(dest_fd, path, false)? {
                    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::NotFound {
                            return Err(error.into());
                        }
                    }
                }
            }
            return Ok((None, None));
        }
        Err(error) => return Err(error.into()),
    };
    let info = input.metadata()?;
    if !info.is_file() || info.nlink() != 1 {
        return refuse("assignment_worktree_unobserved");
    }
    if info.len() > limit {
        return refuse("review_worktree_unsupported_scope");
    }
    let permissions = info.permissions().mode() & 0o7777;
    let (mode, copy_mode) = if review {
        if permissions & 0o7000 != 0 {
            return refuse("review_worktree_unsupported_mode");
        }
        (permissions, permissions)
    } else {
        let executable = permissions & 0o111;
        (executable, 0o644 | executable)
    };
    let mut copy = if let Some((destination, dest_fd)) = overlay {
        safe(destination, path, review)?;
        let Some((parent, name)) = parent_for_copy(dest_fd, path, true)? else {
            return refuse("assignment_worktree_unobserved");
        };
        let file = open_relative(
            &parent,
            name.to_str()
                .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?,
            libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK,
            0o644,
        )?;
        let observed = file.metadata()?;
        if !observed.is_file() || observed.nlink() != 1 {
            return refuse("assignment_worktree_unobserved");
        }
        file.set_len(0)?;
        file.set_permissions(Permissions::from_mode(copy_mode))?;
        Some(BufWriter::new(file))
    } else {
        None
    };
    let mut hash = Sha256::new();
    let mut len = 0u64;
    let mut text = (retain && info.len() <= MAX_MERGE_TEXT_BYTES).then(Vec::new);
    let mut buf = [0; 65536];
    loop {
        let count = input.read(&mut buf)?;
        if count == 0 {
            break;
        }
        len += count as u64;
        if len > info.len() {
            return refuse("assignment_worktree_conflict");
        }
        hash.update(&buf[..count]);
        if let Some(output) = &mut copy {
            output.write_all(&buf[..count])?;
        }
        if let Some(text) = &mut text {
            text.extend_from_slice(&buf[..count]);
        }
    }
    if len != info.len()
        || file_stamp(&input.metadata()?) != file_stamp(&info)
        || file_stamp(&root.join(path).symlink_metadata()?) != file_stamp(&info)
    {
        return refuse("assignment_worktree_conflict");
    }
    if let Some(mut output) = copy {
        output.flush()?;
        let observed = output.get_ref().metadata()?;
        let target_path = overlay.expect("copy has a destination").0.join(path);
        if observed.len() != len
            || observed.mode() & 0o7777 != copy_mode
            || file_stamp(&target_path.symlink_metadata()?) != file_stamp(&observed)
        {
            return refuse("assignment_worktree_unobserved");
        }
    }
    let text = text
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|text| !text.contains('\0'));
    Ok((Some((mode, format!("{:x}", hash.finalize()))), text))
}

pub(in crate::workspace) fn version(root: &Path, path: &str) -> CoreResult<Option<Fingerprint>> {
    observe_file(root, &File::open(root)?, path, None, false, false).map(|(version, _)| version)
}

/// Match the full permissions and content recorded by scan_review.
pub(in crate::workspace) fn visit_review_paths(
    root: &Path,
    head: &str,
    paths: &BTreeSet<String>,
    mut visit: impl FnMut(&str, Option<Fingerprint>) -> CoreResult<()>,
) -> CoreResult<()> {
    require_head(root, head)?;
    super::no_submounts(root)?;
    let root_fd = File::open(root)?;
    for path in paths {
        let (version, _) = observe_file(root, &root_fd, path, None, false, true)?;
        visit(path, version)?;
    }
    require_head(root, head)
}

/// Import only normalized, stage-zero regular file entries into the private
/// index. The canonical index is read using Git plumbing, never refreshed.
pub(in crate::workspace) fn review_index(
    root: &Path,
    head: &str,
    destination: Option<&Path>,
) -> CoreResult<String> {
    require_head(root, head)?;
    visible_index(root, &[".".to_owned()])?;
    let mut import = destination
        .map(|root| {
            git(root)
                .args(["update-index", "-z", "--index-info"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
        })
        .transpose()?;
    let mut hash = Sha256::new();
    let result = records(git(root).args(["ls-files", "--stage", "-z"]), |record| {
        let header = record
            .split(|byte| *byte == b'\t')
            .next()
            .unwrap_or_default();
        if !(header.starts_with(b"100644 ") || header.starts_with(b"100755 "))
            || !header.ends_with(b" 0")
        {
            return refuse("review_worktree_unsupported_index");
        }
        hash.update(record);
        hash.update([0]);
        if let Some(pipe) = import.as_mut().and_then(|child| child.stdin.as_mut()) {
            pipe.write_all(record)?;
            pipe.write_all(&[0])?;
        }
        Ok(())
    });
    if let Some(mut child) = import {
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        if result.is_ok() && !status.success() {
            return refuse("review_worktree_unsupported_index");
        }
    }
    result?;
    require_head(root, head)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Copies of other actors' files are taken from a checkout that stays live. A
/// file that changed while it was being read is read again; only a file that
/// keeps changing fails the copy. Plain observation never retries.
fn retry_concurrent_change<T>(
    copying: bool,
    mut attempt: impl FnMut() -> CoreResult<T>,
) -> CoreResult<T> {
    let mut tries = 0u32;
    loop {
        match attempt() {
            Err(error)
                if copying
                    && tries < 4
                    && matches!(
                        error.code(),
                        "assignment_worktree_conflict" | "assignment_worktree_unobserved"
                    ) =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(15 * u64::from(tries)));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_copy_that_raced_a_writer_is_read_again_and_a_persistent_change_still_fails() {
        let mut calls = 0;
        let ok = retry_concurrent_change(true, || {
            calls += 1;
            if calls < 3 {
                refuse("assignment_worktree_conflict")
            } else {
                Ok(calls)
            }
        });
        assert_eq!(ok.unwrap(), 3);
        let mut calls = 0;
        let failed: CoreResult<()> = retry_concurrent_change(true, || {
            calls += 1;
            refuse("assignment_worktree_conflict")
        });
        assert_eq!(failed.unwrap_err().code(), "assignment_worktree_conflict");
        assert_eq!(calls, 5);
        let mut calls = 0;
        let plain: CoreResult<()> = retry_concurrent_change(false, || {
            calls += 1;
            refuse("assignment_worktree_conflict")
        });
        assert!(plain.is_err());
        assert_eq!(calls, 1);
        let mut calls = 0;
        let other: CoreResult<()> = retry_concurrent_change(true, || {
            calls += 1;
            refuse("review_worktree_unsupported_mode")
        });
        assert!(other.is_err());
        assert_eq!(calls, 1);
    }
}

/// The same visible empty-directory inventory used by the service's complete
/// project observation. Directory handles stay below root across concurrent
/// renames; symlinks, nested checkouts and ignored/private trees are not walked.
pub(in crate::workspace) fn review_empty_directories(root: &Path) -> CoreResult<Vec<String>> {
    let mut pruned = BTreeSet::new();
    records(
        git(root).args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ]),
        |raw| {
            if let Some(raw) = raw.strip_suffix(b"/") {
                let path = std::str::from_utf8(raw)
                    .map_err(|_| CoreError::Refused("review_worktree_source_changed"))?;
                pruned.insert(path.to_owned());
            }
            Ok(())
        },
    )?;
    let root = File::open(root)?;
    let mut pending = vec![String::new()];
    let mut empty = BTreeSet::new();
    let mut seen = 0usize;
    while let Some(relative) = pending.pop() {
        let directory = if relative.is_empty() {
            root.try_clone()?
        } else {
            open_relative(&root, &relative, libc::O_RDONLY | libc::O_DIRECTORY, 0)?
        };
        let mut any = false;
        for entry in fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
            let entry = entry?;
            any = true;
            seen += 1;
            if seen > 200_000 {
                return refuse("review_worktree_unsupported_scope");
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or(CoreError::Refused("review_worktree_source_changed"))?;
            if matches!(name, ".git" | ".cortex" | ".cortex-dev")
                || (relative.is_empty() && name == crate::project_tmp::DIRECTORY)
            {
                continue;
            }
            let child = if relative.is_empty() {
                name.to_owned()
            } else {
                format!("{relative}/{name}")
            };
            if pruned.contains(&child) {
                continue;
            }
            let child_fd = open_relative(&root, &child, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            match fs::symlink_metadata(format!("/proc/self/fd/{}/.git", child_fd.as_raw_fd())) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            pending.push(child);
        }
        if !any && !relative.is_empty() {
            empty.insert(relative);
        }
    }
    Ok(empty.into_iter().collect())
}

/// Copy directory shape only inside the witnessed, unlaunched review checkout.
/// Deleting a tracked file can leave an empty clone directory that the source
/// no longer has; remove only those empty directories, never a file or content.
pub(in crate::workspace) fn align_review_directories(
    root: &Path,
    expected: &[String],
) -> CoreResult<()> {
    let expected_set: BTreeSet<_> = expected.iter().cloned().collect();
    let root_fd = File::open(root)?;
    for pass in 0..=64 {
        let extra: Vec<_> = review_empty_directories(root)?
            .into_iter()
            .filter(|path| !expected_set.contains(path))
            .collect();
        if extra.is_empty() {
            break;
        }
        if pass == 64 {
            return refuse("review_worktree_unsupported_scope");
        }
        for path in extra {
            let Some((parent, name)) = parent_for_copy(&root_fd, &path, false)? else {
                return refuse("review_worktree_source_changed");
            };
            if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
    for path in expected {
        RelativePath::new(path)?;
        let Some((parent, name)) = parent_for_copy(&root_fd, path, true)? else {
            return refuse("review_worktree_source_changed");
        };
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(std::io::Error::last_os_error().into());
        }
        open_relative(&root_fd, path, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    }
    if review_empty_directories(root)? != expected {
        return refuse("review_worktree_source_changed");
    }
    Ok(())
}

/// Stream every Git-visible input, including unchanged tracked bytes. A
/// reviewer cannot use a partial snapshot when a file or index is unsupported.
pub(in crate::workspace) fn scan_review(
    root: &Path,
    head: &str,
    scope: &[String],
    overlay: Option<&Path>,
    visit: impl FnMut(&str, Option<Fingerprint>) -> CoreResult<()>,
) -> CoreResult<()> {
    let mut ignored = BTreeSet::new();
    scan_checkout_inputs(
        root,
        head,
        scope,
        overlay,
        |raw| {
            let fresh = ignored.insert(raw.to_vec());
            if ignored.len() > integration::MAX_FILES {
                return refuse("review_worktree_unsupported_scope");
            }
            Ok(fresh)
        },
        visit,
    )
}

fn scan_checkout_inputs(
    root: &Path,
    head: &str,
    scope: &[String],
    overlay: Option<&Path>,
    mut include_ignored: impl FnMut(&[u8]) -> CoreResult<bool>,
    mut visit: impl FnMut(&str, Option<Fingerprint>) -> CoreResult<()>,
) -> CoreResult<()> {
    require_head(root, head)?;
    super::no_submounts(root)?;
    let root_fd = File::open(root)?;
    let overlay_fd = overlay.map(File::open).transpose()?;
    let mut observe = |raw: &[u8]| {
        let path = std::str::from_utf8(raw)
            .map_err(|_| CoreError::Refused("assignment_worktree_unobserved"))?;
        let (version, _) = retry_concurrent_change(overlay.is_some(), || {
            observe_file(
                root,
                &root_fd,
                path,
                overlay.zip(overlay_fd.as_ref()),
                false,
                true,
            )
        })?;
        visit(path, version)
    };
    records(
        git(root).args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]),
        &mut observe,
    )?;
    ignored_inventory(root, scope, |raw| {
        if include_ignored(raw)? {
            observe(raw)?;
        }
        Ok(())
    })?;
    require_head(root, head)
}

/// Read-only custody evidence has no patch transport size or shape constraint.
/// The index, ref and file manifest must all still match at a later launch.
/// For a watch, bind the exact status file separately so the trusted probe can
/// advance just its fingerprint. No path prefix or Git index entry is exempt.
pub(in crate::workspace) fn checkpoint_input_digest(
    root: &Path,
    head: &str,
    scope: &[String],
    watch: Option<&str>,
) -> CoreResult<(String, Option<Fingerprint>)> {
    let reference = documented_ref(root)?;
    let index = review_index(root, head, None)?;
    let mut hash = Sha256::new();
    let mut feed = |value: &[u8]| {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    };
    let version = if watch.is_some() {
        "assignment-checkpoint-v3"
    } else {
        "assignment-checkpoint-v2"
    };
    for field in [version, head, &reference, &index] {
        feed(field.as_bytes());
    }
    if let Some(path) = watch {
        feed(path.as_bytes());
    }
    let mut status = None;
    // Scope iteration is stable for the stored plan. Hash duplicate matches
    // in place without retaining the ignored path list.
    scan_checkout_inputs(
        root,
        head,
        scope,
        None,
        |_| Ok(true),
        |path, state| {
            if Some(path) == watch {
                if status.as_ref().is_some_and(|prior| prior != &state) {
                    return refuse("assignment_worktree_conflict");
                }
                status = Some(state);
                return Ok(());
            }
            feed(path.as_bytes());
            if let Some((mode, fingerprint)) = state {
                feed(&mode.to_le_bytes());
                feed(fingerprint.as_bytes());
            } else {
                feed(b"");
            }
            Ok(())
        },
    )?;
    // Ignored status files may lie outside the declared edit scope. Include
    // them as well, and distinguish an absent file from an unreadable one.
    let status = match (watch, status) {
        (Some(path), None) => observe_file(root, &File::open(root)?, path, None, false, true)?.0,
        (_, observed) => observed.flatten(),
    };
    if review_index(root, head, None)? != index {
        return refuse("assignment_worktree_outcome_unknown");
    }
    require_target(root, head, Some(&reference))?;
    Ok((format!("{:x}", hash.finalize()), status))
}

pub(in crate::workspace) fn index_digest(root: &Path, paths: &[String]) -> CoreResult<String> {
    if paths.is_empty() {
        return Ok(digest(&[]));
    }
    let paths = paths
        .iter()
        .map(|path| path.as_bytes())
        .collect::<BTreeSet<_>>();
    records(git(root).args(["ls-files", "-v", "-z"]), |entry| {
        let path = entry
            .get(2..)
            .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?;
        if paths.contains(path) && !entry.starts_with(b"H ") {
            return refuse("assignment_worktree_unsupported_patch");
        }
        Ok(())
    })?;
    let mut index = Sha256::new();
    records(git(root).args(["ls-files", "--stage", "-z"]), |entry| {
        let tab = entry
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or(CoreError::Refused("assignment_worktree_unobserved"))?;
        if paths.contains(&entry[tab + 1..]) {
            index.update(entry);
            index.update([0]);
        }
        Ok(())
    })?;
    Ok(format!("{:x}", index.finalize()))
}

pub(in crate::workspace) fn scan_baseline(
    root: &Path,
    head: &str,
    scope: &[String],
    overlay: Option<&Path>,
    mut visit: impl FnMut(&str, Option<Fingerprint>, Option<String>) -> CoreResult<()>,
) -> CoreResult<()> {
    require_head(root, head)?;
    super::no_submounts(root)?;
    if !supported_scope(scope) {
        return refuse("assignment_worktree_outside_scope");
    }
    visible_index(root, &[".".to_owned()])?;
    let root_fd = File::open(root)?;
    let overlay_fd = overlay.map(File::open).transpose()?;
    inventory(root, scope, |path| {
        let (version, text) = observe_file(
            root,
            &root_fd,
            path,
            overlay.zip(overlay_fd.as_ref()),
            overlay.is_some() && covered(scope, path),
            false,
        )?;
        visit(path, version, text)
    })?;
    require_head(root, head)
}

pub(in crate::workspace) fn visit_baseline(
    root: &Path,
    head: &str,
    scope: &[String],
    mut visit: impl FnMut(&str, Option<Fingerprint>) -> CoreResult<()>,
) -> CoreResult<()> {
    scan_baseline(root, head, scope, None, |path, version, _| {
        visit(path, version)
    })
}

pub(in crate::workspace) fn delta_with_lookup(
    source: &Path,
    head: &str,
    scope: &[String],
    visit_known: impl FnOnce(
        &mut dyn FnMut(&str, Option<Fingerprint>) -> CoreResult<()>,
    ) -> CoreResult<()>,
    mut lookup: impl FnMut(&str) -> CoreResult<Option<Option<Fingerprint>>>,
) -> CoreResult<Baseline> {
    require_head(source, head)?;
    super::no_submounts(source)?;
    visible_index(source, &[".".into()])?;
    if !integration::clean_target_index(source)? {
        return refuse("assignment_worktree_unsupported_patch");
    }
    let source_fd = File::open(source)?;
    let mut delta = Baseline::new();
    let mut compare = |path: &str, initial: Option<Fingerprint>| {
        let (current, _) = observe_file(source, &source_fd, path, None, false, false)?;
        if current == initial {
            return Ok(());
        }
        if !covered(scope, path) {
            return refuse("assignment_worktree_outside_scope");
        }
        delta.insert(path.to_owned(), current);
        Ok(())
    };
    // A worker can restore a dirty input to HEAD or delete an inherited
    // untracked file. Neither case necessarily appears in Git's status.
    visit_known(&mut compare)?;
    inventory(source, scope, |path| {
        if lookup(path)?.is_some() {
            return Ok(());
        }
        compare(path, original(source, head, &Baseline::new(), path)?)
    })?;
    require_head(source, head)?;
    Ok(delta)
}

pub(in crate::workspace) fn delta(
    source: &Path,
    head: &str,
    scope: &[String],
    snapshot: &Baseline,
) -> CoreResult<Baseline> {
    delta_with_lookup(
        source,
        head,
        scope,
        |visit| {
            for (path, fingerprint) in snapshot {
                visit(path, fingerprint.clone())?;
            }
            Ok(())
        },
        |path| Ok(snapshot.get(path).cloned()),
    )
}

pub(in crate::workspace) fn original(
    root: &Path,
    head: &str,
    snapshot: &Baseline,
    path: &str,
) -> CoreResult<Option<Fingerprint>> {
    if let Some(version) = snapshot.get(path) {
        return Ok(version.clone());
    }
    let tree = checked(git(root).args(["--literal-pathspecs", "ls-tree", "-z", head, "--", path]))?;
    if tree.is_empty() {
        return Ok(None);
    }
    let Some(tab) = tree.iter().position(|byte| *byte == b'\t') else {
        return refuse("assignment_worktree_unobserved");
    };
    if tree.get(tab + 1..tree.len() - 1) != Some(path.as_bytes()) {
        return refuse("assignment_worktree_unobserved");
    }
    let mode = if tree.starts_with(b"100644 blob ") {
        0
    } else if tree.starts_with(b"100755 blob ") {
        0o111
    } else {
        return refuse("assignment_worktree_unsupported_patch");
    };
    let bytes = checked(git(root).args(["cat-file", "blob", &format!("{head}:{path}")]))?;
    Ok(Some((mode, digest(&bytes))))
}

/// True when the destination file is exactly the version committed at `head`
/// and a commit after `base` changed it: a recorded commit, not an unknown
/// working edit, explains why it differs from the copy's original.
pub(in crate::workspace) fn committed_since(
    root: &Path,
    base: &str,
    head: &str,
    path: &str,
    current: &Fingerprint,
) -> CoreResult<bool> {
    if head == base {
        return Ok(false);
    }
    let empty = Baseline::new();
    let committed = original(root, head, &empty, path)?;
    Ok(committed.as_ref() == Some(current) && original(root, base, &empty, path)? != committed)
}

pub(in crate::workspace) type MergeOutcome =
    Result<(Transfer, Baseline, bool), Vec<integration::ConflictFile>>;

pub(in crate::workspace) fn effect(
    target: &Path,
    source: &Path,
    before: &Baseline,
    delta: &Baseline,
    original: &Baseline,
    mut base_text: impl FnMut(&str, &Fingerprint) -> CoreResult<String>,
    resolutions: Option<&serde_json::Map<String, serde_json::Value>>,
) -> CoreResult<MergeOutcome> {
    let mut transfer = Transfer::empty();
    let mut after = Baseline::new();
    let mut conflicts = Vec::new();
    let mut merged = false;
    let mut reached_resolutions = 0;
    for (path, expected) in delta {
        let current = before[path].as_ref();
        let base = original[path].as_ref();
        if expected.is_none() {
            if current != base || current.is_none() || version(source, path)?.is_some() {
                return refuse("assignment_worktree_conflict");
            }
            transfer.append_removal(target, path, current.expect("observed deletion preimage"))?;
            after.insert(path.clone(), None);
            continue;
        }
        let (mode, incoming) = integration::read_regular_file(source, path)?;
        let output = (mode, digest(&incoming));
        if expected.as_ref() != Some(&output) {
            return refuse("assignment_worktree_conflict");
        }
        let bytes = if current == base || current == Some(&output) {
            incoming
        } else {
            let (Some(base), Some(current)) = (base, current) else {
                return refuse("assignment_worktree_conflict");
            };
            let (target_mode, target_bytes) = integration::read_regular_file(target, path)?;
            if target_mode != mode || mode != base.0 || &(mode, digest(&target_bytes)) != current {
                return refuse("assignment_worktree_conflict");
            }
            let base_text = base_text(path, base)?;
            if digest(base_text.as_bytes()) != base.1 {
                return refuse("assignment_worktree_conflict_changed");
            }
            merged = true;
            match integration::merge_text(target, &target_bytes, base_text.as_bytes(), &incoming)? {
                Some(bytes) => bytes,
                None => match resolutions
                    .and_then(|values| values.get(path))
                    .and_then(serde_json::Value::as_str)
                {
                    Some(text) => {
                        reached_resolutions += 1;
                        text.as_bytes().to_vec()
                    }
                    None => {
                        conflicts.push(integration::ConflictFile {
                            path: path.clone(),
                            base_sha256: base.1.clone(),
                            target_sha256: current.1.clone(),
                            source_sha256: output.1,
                        });
                        continue;
                    }
                },
            }
        };
        let output = (mode, digest(&bytes));
        transfer.append_exact(target, path, current, output.clone(), &bytes)?;
        after.insert(path.clone(), Some(output));
    }
    if !conflicts.is_empty() {
        return Ok(Err(conflicts));
    }
    if resolutions.is_some_and(|resolved| resolved.len() != reached_resolutions) {
        return refuse("assignment_worktree_conflict_changed");
    }
    Ok(Ok((transfer, after, merged)))
}

//! Channel-local read coverage and no-follow project file effects.
use base64::Engine;
use cortex_core::{
    access::review_template,
    channels::{self, Credential, Identity},
    lifecycle::{self, waits},
    scheduler::policy,
    CoreError, CoreResult, Store,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
};
mod stream;
pub(super) fn digest(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}
pub(super) fn supports(n: &str) -> bool {
    matches!(
        n,
        "command_status"
            | "project_read"
            | "project_write"
            | "project_edit"
            | "project_search"
            | "project_glob"
            | "access_request"
            | "read_large_output"
    )
}
fn text<'a>(v: &'a Value, k: &str) -> CoreResult<&'a str> {
    v[k].as_str().ok_or(CoreError::Refused("invalid_arguments"))
}
/// Protected project paths the gateway reaches only through a runtime decision
/// (`native_access::admit_protected`): Cortex private state, the live store files
/// inside it, Git control files and credential files
/// ([`crate::native_engine_policy::credential_file`]; decided for writes only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Protected {
    Private,
    LiveStore,
    Git,
    Credential,
}
const PRIVATE_NAMES: [&str; 4] = [
    ".cortex",
    ".cortex-dev",
    ".cortex-dev-owner.json",
    ".cortex-workspace-dev.json",
];
/// The protection of a project-relative path, if any.
pub(super) fn protected(root: &Path, path: &str) -> Option<Protected> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.iter().any(|p| PRIVATE_NAMES.contains(p)) {
        return Some(
            if crate::native_engine_policy::live_store_file(&root.join(path)) {
                Protected::LiveStore
            } else {
                Protected::Private
            },
        );
    }
    if parts.contains(&".git") {
        return Some(Protected::Git);
    }
    crate::native_engine_policy::credential_file(path).then_some(Protected::Credential)
}
pub(super) fn review_protected(root: &Path, path: &str) -> bool {
    match protected(root, path) {
        Some(Protected::Credential) => !review_template(path),
        Some(_) => true,
        None => false,
    }
}

thread_local! {
    /// The protected path the runtime admitted for the gateway call running on
    /// this thread (the store's publication lane runs each call to its end).
    static ADMITTED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}
/// Admits one protected path (and the parents an effect on it creates) for the
/// duration of one gateway call on this thread.
pub(super) struct Admitted;
impl Admitted {
    pub(super) fn enter(path: &str) -> Self {
        ADMITTED.with(|a| *a.borrow_mut() = Some(path.to_owned()));
        Self
    }
}
impl Drop for Admitted {
    fn drop(&mut self) {
        ADMITTED.with(|a| *a.borrow_mut() = None);
    }
}
fn admitted(path: &str) -> bool {
    ADMITTED.with(|a| {
        a.borrow()
            .as_deref()
            .is_some_and(|p| p == path || p.starts_with(&format!("{path}/")))
    })
}
pub(super) fn safe(path: &str) -> CoreResult<()> {
    if path == "." {
        return Ok(());
    }
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '\0'])
        || path.split('/').any(|p| {
            p.is_empty()
                || p == "."
                || p == ".."
                // A protected name passes only for the path the runtime admitted.
                || ((p == ".git" || PRIVATE_NAMES.contains(&p)) && !admitted(path))
        })
    {
        return Err(CoreError::Refused("private_or_invalid_path"));
    }
    Ok(())
}
pub(super) fn writable(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    path: Option<&str>,
) -> CoreResult<()> {
    writable_for_command(db, i, path, None)
}

/// A released process can renew its existing lease while its own result is
/// awaited. The normal admission path does not pass a command reference.
pub(super) fn writable_for_command(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    path: Option<&str>,
    released: Option<&str>,
) -> CoreResult<()> {
    if crate::native_engine_policy::read_only(i) {
        return Err(CoreError::Refused("writing_worker_required"));
    }
    // An answer plan only investigates: no worker of it writes the project.
    if cortex_core::lifecycle::plan::answer_plan(db, &i.task)? {
        return Err(CoreError::Refused("answer_plan_read_only"));
    }
    // A read-only sprint planning task never writes the project.
    if cortex_core::lifecycle::sprint_planning::enabled(db, &i.task)? {
        return Err(CoreError::Refused("read_only_task_writer_refused"));
    }
    let a = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("writing_worker_required"))?;
    if let Some(reference) = released {
        waits::check_command_lease_tx(db, &i.task, a, reference)?;
    } else {
        waits::check_mutation_tx(db, &i.task, a)?;
    }
    if let Some(path) = path {
        safe(path)?;
        if policy::proposal_scope(db, &i.task, a)?
            .iter()
            .any(|file| policy::overlaps(path, &file.path))
        {
            return Err(CoreError::Refused("shared_file_proposal_only"));
        }
        // The owner's write denials in force at this write (lifted ones excluded).
        if cortex_core::lifecycle::steering::denials(db, &i.task)?
            .iter()
            .any(|p| policy::overlaps(path, p))
        {
            return Err(CoreError::Refused("write_denied"));
        }
        // The project's own agent/rule files (the path itself or below it), unless
        // the owner named or lifted them. An ancestor directory such as `docs` stays writable.
        if cortex_core::lifecycle::steering::rule_file_protections(db, &i.task)?
            .iter()
            .any(|p| path == p || path.starts_with(&format!("{p}/")))
        {
            return Err(CoreError::Refused("rule_file_protected"));
        }
    }
    Ok(())
}
/// Match the actual descriptor-relative destination and every parent this
/// effect may create. Permission checks and no-follow publication still apply.
pub(super) struct WorkerLeaseFence(
    Option<(
        cortex_core::store::owner_file_leases::Checkout,
        Vec<cortex_core::store::owner_file_leases::RelativePath>,
    )>,
);

impl WorkerLeaseFence {
    pub(super) fn new(root: &Path, path: &str, parents: &[String]) -> CoreResult<Self> {
        use cortex_core::store::owner_file_leases::{Checkout, RelativePath};
        if path == "." {
            // The only supported effect at "." is the no-op mkdir.
            return Ok(Self(None));
        }
        if admitted(path) {
            // The owner's editor never leases a protected path (Cortex state, Git
            // controls), so an admitted write cannot conflict with an owner lease.
            return Ok(Self(None));
        }
        let mut paths = vec![RelativePath::new(path)?];
        // The highest missing parent covers its entire ancestor chain.
        if let Some(parent) = parents.first() {
            paths.push(RelativePath::new(parent)?);
        }
        Ok(Self(Some((Checkout::identify(root)?, paths))))
    }

    pub(super) fn check(&self, db: &rusqlite::Transaction<'_>) -> CoreResult<()> {
        match &self.0 {
            Some((checkout, paths)) => {
                cortex_core::store::owner_file_leases::validate_worker_paths_tx(db, checkout, paths)
            }
            None => Ok(()),
        }
    }
}

pub(super) fn lease_denial(binding: Option<&Value>) -> Value {
    let mut receipt =
        json!({"complete":true, "reply":crate::native_tool_errors::reply("owner_file_lease_held")});
    if let Some(binding) = binding {
        receipt["checkout"] = binding.clone();
    }
    receipt
}

/// Exact worktree identity attached to MCP observations. The channel is
/// authenticated before this lookup; its epoch must still own the task.
pub(super) fn checkout_binding(store: &Store, i: &Identity) -> CoreResult<Option<Value>> {
    store.read(|db| {
        let owner = db
            .query_row(
                "SELECT owner_ref FROM task_owners WHERE task_id=? AND epoch=?",
                (&i.task, i.epoch),
                |row| row.get(0),
            )
            .optional()?
            .ok_or(CoreError::Refused("stale_owner"))?;
        checkout_binding_for(store, db, &i.task, owner, i.epoch, i.assignment.as_deref())
    })
}

fn checkout_binding_for(
    store: &Store,
    db: &rusqlite::Connection,
    task: &str,
    owner: String,
    epoch: i64,
    assignment: Option<&str>,
) -> CoreResult<Option<Value>> {
    let binding = cortex_core::workspace::worktrees::resolve_for_assignment_on(
        db,
        store.key(),
        task,
        &cortex_core::ownership::OwnerEpoch { owner, epoch },
        assignment,
    )?;
    Ok(binding.worktree.map(|w| {
        json!({
            "id":w.id, "root":w.path, "logical":binding.logical.checkout_root(), "owner_epoch":epoch
        })
    }))
}

pub(super) fn retained_checkout_matches(
    store: &Store,
    task: &str,
    binding: &Value,
) -> CoreResult<bool> {
    store.read(|db| {
        let Some(epoch) = binding["owner_epoch"].as_i64() else {
            return Ok(false);
        };
        let owner: Option<String> = db
            .query_row(
                "SELECT owner_ref FROM task_owners WHERE task_id=? AND epoch=?",
                (task, epoch),
                |row| row.get(0),
            )
            .optional()?;
        let Some(owner) = owner else {
            return Ok(false);
        };
        let assignment = cortex_core::workspace::worktrees::assignments::assignment_for_receipt(
            db, task, binding,
        )?;
        match checkout_binding_for(store, db, task, owner, epoch, assignment.as_deref()) {
            Ok(current) => Ok(current.as_ref() == Some(binding)),
            Err(CoreError::Refused(_)) => Ok(false),
            Err(error) => Err(error),
        }
    })
}

/// Current working checkout, not the logical root used by the shared store.
pub(super) fn task_root(db: &rusqlite::Connection, task: &str) -> CoreResult<std::path::PathBuf> {
    let path: String = db.query_row(
        "SELECT coalesce((SELECT workspace_root FROM task_workspaces WHERE task_id=t.id),
                         project_root) FROM tasks t WHERE id=?",
        [task],
        |r| r.get(0),
    )?;
    Ok(path.into())
}

pub(super) fn identity_root(
    db: &rusqlite::Connection,
    identity: &Identity,
) -> CoreResult<std::path::PathBuf> {
    if let Some(assignment) = identity.assignment.as_deref() {
        if let Some(root) =
            cortex_core::workspace::worktrees::assignments::root_on(db, &identity.task, assignment)?
        {
            return Ok(root);
        }
    }
    task_root(db, &identity.task)
}

/// Effective paths for a current writer. Command callers must authenticate the
/// ready channel in this same transaction and separately confine the OS view.
pub(super) fn effective_write_scope(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
) -> CoreResult<Vec<String>> {
    writable(db, i, None)?;
    let scope: String = db
        .query_row(
            "SELECT n.scope_json FROM runtime_nodes n JOIN runtime_tasks t
          ON n.task_id=t.task_id AND n.revision=t.revision
         WHERE n.task_id=? AND n.assignment_ref=? AND n.status='running'
           AND n.result_json IS NULL AND n.stage='execution'",
            (&i.task, &i.assignment),
            |r| r.get(0),
        )
        .optional()?
        .ok_or(CoreError::Refused("stale_assignment"))?;
    policy::effective_scope_tx(db, &i.task, i.assignment.as_deref(), &scope)
}

pub(super) use policy::scope_covers;

/// Check the target against the writer's current policy. This does not
/// replace descriptor-relative, no-follow traversal for the effect.
pub(super) fn writable_target(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    root: &Path,
    path: &str,
    scoped: bool,
) -> CoreResult<()> {
    writable(db, i, Some(path))?;
    if crate::native_engine_policy::live_store_file(&root.join(path)) {
        return Err(CoreError::Refused("cortex_live_store"));
    }
    if crate::native_engine_policy::project_private(Path::new(path)) && !admitted(path) {
        return Err(CoreError::Refused("private_or_invalid_path"));
    }
    if scoped {
        if identity_root(db, i)? != root {
            return Err(CoreError::Refused("project_context_conflict"));
        }
        if !effective_write_scope(db, i)?
            .iter()
            .any(|s| scope_covers(s, path))
        {
            return Err(CoreError::Refused("write_outside_assignment_scope"));
        }
    }
    Ok(())
}

/// Authorize every missing parent before the first mkdir. The returned names
/// are the only prefixes the effect may create.
pub(super) fn missing_parents(
    root: &Path,
    path: &str,
    mut check: impl FnMut(&str) -> CoreResult<()>,
) -> CoreResult<Vec<String>> {
    let mut missing = Vec::new();
    for (index, (end, _)) in path.match_indices('/').enumerate() {
        let prefix = &path[..end];
        match root.join(prefix).symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.file_type().is_symlink() => {
                return Err(CoreError::Refused("symlink_refused"))
            }
            Ok(_) => return Err(CoreError::Refused("gateway_path_exists")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                check(prefix).map_err(|error| match error {
                    CoreError::Refused("write_outside_assignment_scope") => {
                        CoreError::MissingParentOutsideAssignmentScope { depth: index + 1 }
                    }
                    other => other,
                })?;
                missing.push(prefix.to_owned());
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(missing)
}

fn authorize(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    c: &Credential,
    path: Option<&str>,
) -> CoreResult<()> {
    let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
    if &current != i {
        return Err(CoreError::Refused("channel_identity_changed"));
    }
    writable(db, i, path)
}
// A bind mount can alias another project or store without a symlink.
pub(super) fn openat(folder: &File, name: &str, flags: i32) -> CoreResult<File> {
    let name = std::ffi::CString::new(name).map_err(|_| CoreError::Refused("invalid_path"))?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    // RESOLVE_NO_SYMLINKS rejects every component, including the leaf. Adding
    // O_NOFOLLOW here can turn a symlink to a directory into ENOTDIR.
    // openat2 rejects O_NONBLOCK with O_PATH; an O_PATH descriptor never opens
    // a special file for I/O. Ordinary I/O opens remain nonblocking.
    let nonblock = if flags & libc::O_PATH == 0 {
        libc::O_NONBLOCK
    } else {
        0
    };
    how.flags = (flags | libc::O_CLOEXEC | nonblock) as u64;
    if flags & libc::O_CREAT != 0 {
        how.mode = 0o644;
    }
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            folder.as_raw_fd(),
            name.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ELOOP) => CoreError::Refused("symlink_refused"),
            Some(libc::EXDEV) => CoreError::Refused("project_mount_alias_refused"),
            Some(libc::ENOSYS | libc::EINVAL) => {
                CoreError::Refused("project_traversal_unavailable")
            }
            _ => error.into(),
        });
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
fn parent(root: &Path, path: &str) -> CoreResult<(File, String)> {
    parent_for_effect(root, path, &[])
}

fn parent_for_effect(root: &Path, path: &str, missing: &[String]) -> CoreResult<(File, String)> {
    safe(path)?;
    if path == "." {
        return Err(CoreError::Refused("regular_file_required"));
    }
    let (prefix, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut folder = open_project_root(root)?;
    let mut end = 0;
    for part in prefix.split('/').filter(|p| !p.is_empty()) {
        end += part.len();
        let opened = openat(&folder, part, libc::O_RDONLY | libc::O_DIRECTORY);
        folder = match opened {
            Err(CoreError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound
                    && missing.iter().any(|p| p == &prefix[..end]) =>
            {
                let c = std::ffi::CString::new(part).unwrap();
                let rc = unsafe { libc::mkdirat(folder.as_raw_fd(), c.as_ptr(), 0o755) };
                if rc < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(std::io::Error::last_os_error().into());
                }
                openat(&folder, part, libc::O_RDONLY | libc::O_DIRECTORY)?
            }
            other => other?,
        };
        end += 1;
    }
    Ok((folder, name.to_owned()))
}

pub(super) fn open_project_root(root: &Path) -> CoreResult<File> {
    use std::os::unix::fs::OpenOptionsExt;
    if root.canonicalize()? != root {
        return Err(CoreError::Refused("project_context_conflict"));
    }
    let folder = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    // Test the confinement primitive on this very descriptor before any
    // mutation, including a mkdir whose name does not exist yet.
    openat(&folder, ".", libc::O_RDONLY | libc::O_DIRECTORY)
}
fn bytes(folder: &File, name: &str) -> CoreResult<Option<(Vec<u8>, u32)>> {
    Ok(read_project_entry(folder, name, false)?.map(|(data, mode, _)| (data, mode)))
}

fn file_identity(metadata: &fs::Metadata) -> [u64; 8] {
    [
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        u64::from(metadata.mode()),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ]
}

fn read_project_entry(
    folder: &File,
    name: &str,
    retain_identity: bool,
) -> CoreResult<Option<(Vec<u8>, u32, Option<[u64; 8]>)>> {
    let file = match openat(folder, name, libc::O_RDONLY) {
        Ok(f) => f,
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let m = file.metadata()?;
    // A hard-linked regular file is readable: the descriptor is the project entry.
    // Writes replace the directory entry atomically and never touch the inode.
    if !m.is_file() {
        return Err(CoreError::Refused("regular_unlinked_file_required"));
    }
    let mut b = Vec::new();
    // Text has no attachment-size cap; line delivery remains bounded.
    (&file).take(u64::MAX).read_to_end(&mut b)?;
    let identity = if retain_identity {
        let start = file_identity(&m);
        let end = file_identity(&openat(folder, name, libc::O_PATH)?.metadata()?);
        if start != end || start != file_identity(&file.metadata()?) || m.len() != b.len() as u64 {
            return Err(CoreError::Refused(
                "project_unobservable_changed_while_reading",
            ));
        }
        Some(start)
    } else {
        None
    };
    Ok(Some((b, m.mode() & 0o777, identity)))
}
/// SHA-256 of a project file's current bytes, read the same way `project_read`
/// reads them (descriptor traversal, no symlinks, a regular file; hard links are fine to read).
/// `None` when there are no such bytes to read: missing, a symlink, a directory,
/// or an unreadable entry.
pub(super) fn current_sha256(root: &Path, path: &str) -> Option<String> {
    let (folder, name) = parent(root, path).ok()?;
    let file = openat(&folder, &name, libc::O_RDONLY).ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    // Streamed, and served from the content-hash cache for an unchanged file state.
    Some(stream::scan(&file, file_identity(&m)).ok()?.hash)
}

/// A bounded, no-follow content or absence observation. It does not record a
/// reviewer read: the bytes are never delivered to the reviewer.
pub(super) fn review_file_version(root: &Path, path: &str, budget: &mut u64) -> Option<String> {
    safe(path).ok()?;
    let folder = open_project_root(root).ok()?;
    let current = || {
        let live = open_project_root(root)?;
        let (initial, now) = (folder.metadata()?, live.metadata()?);
        if (initial.dev(), initial.ino()) != (now.dev(), now.ino()) {
            return Err(CoreError::Refused("project_context_conflict"));
        }
        openat(&live, path, libc::O_PATH)
    };
    let absent =
        |e: &CoreError| matches!(e, CoreError::Io(e) if e.kind() == std::io::ErrorKind::NotFound);
    let pinned = match openat(&folder, path, libc::O_PATH) {
        Ok(file) => file,
        Err(e) if absent(&e) && current().is_err_and(|e| absent(&e)) => {
            return Some("absent".into())
        }
        Err(_) => return None,
    };
    let before = pinned.metadata().ok()?;
    if before.is_dir()
        && current()
            .ok()
            .and_then(|current| current.metadata().ok())
            .is_some_and(|metadata| file_identity(&metadata) == file_identity(&before))
    {
        return Some("directory".into());
    }
    if !before.is_file() || before.nlink() != 1 || before.len() > *budget {
        return None;
    }
    // Only open the checked inode for I/O. Reopening by project name would
    // permit a concurrently substituted device, FIFO or hard link.
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd())).ok()?;
    let stable = |file: &File| {
        file.metadata()
            .is_ok_and(|m| m.nlink() == 1 && file_identity(&m) == file_identity(&before))
    };
    if !stable(&file) || !stable(&current().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    let read = (&file).take(before.len() + 1).read_to_end(&mut bytes);
    *budget = budget.saturating_sub(bytes.len() as u64);
    read.ok()?;
    if before.len() != bytes.len() as u64 || !stable(&file) || !stable(&current().ok()?) {
        return None;
    }
    Some(digest(&bytes))
}

#[cfg(test)]
#[test]
fn review_version_observes_only_regular_unaliased_files() {
    let root = std::env::temp_dir().join(format!(
        "review-coverage-{}",
        crate::native_effects::identity().unwrap()
    ));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/ordinary"), b"test").unwrap();
    let mut budget = 8;
    assert_eq!(
        review_file_version(&root, "nested/ordinary", &mut budget),
        Some(digest(b"test"))
    );
    assert_eq!(budget, 4);
    fs::hard_link(root.join("nested/ordinary"), root.join("alias")).unwrap();
    assert_eq!(review_file_version(&root, "alias", &mut budget), None);
    std::os::unix::fs::symlink("ordinary", root.join("nested/symlink")).unwrap();
    assert_eq!(
        review_file_version(&root, "nested/symlink", &mut budget),
        None
    );
    let fifo =
        std::ffi::CString::new(root.join("nested/fifo").as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(review_file_version(&root, "nested/fifo", &mut budget), None);
    assert_eq!(
        review_file_version(&root, "nested/gone", &mut budget),
        Some("absent".into())
    );
    assert_eq!(budget, 4);
    fs::remove_dir_all(&root).unwrap();
}

pub(super) fn memory_source_path(path: &str) -> bool {
    cortex_core::store::fact_memory::source_path(path)
        && !crate::native_engine_policy::project_private(Path::new(path))
        && !path
            .split('/')
            .any(crate::native_engine_policy::credential_file)
}

pub(super) fn memory_sha256(root: &Path, path: &str) -> Option<String> {
    const FILE_BYTES: u64 = 256 * 1024;
    if !memory_source_path(path) {
        return None;
    }
    let (folder, name) = parent(root, path).ok()?;
    let mut file = openat(&folder, &name, libc::O_RDONLY).ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() || before.nlink() != 1 || before.len() > FILE_BYTES {
        return None;
    }
    let mut content = Vec::new();
    (&mut file)
        .take(FILE_BYTES + 1)
        .read_to_end(&mut content)
        .ok()?;
    let after = openat(&folder, &name, libc::O_PATH).ok()?.metadata().ok()?;
    (content.len() as u64 == before.len()
        && before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec())
    .then(|| digest(&content))
}
/// The identity of the model's current context stretch on this channel: its attempt, its
/// engine session and the number of context generations (each observed compaction adds
/// one) recorded for that session.
fn context_epoch(store: &Store, i: &Identity) -> CoreResult<String> {
    let session = format!(
        "native:{}:{}",
        i.attempt,
        i.session.as_deref().unwrap_or("")
    );
    let generations: i64 = store.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM context_generations WHERE engine_session_ref=?",
            [&session],
            |r| r.get(0),
        )?)
    })?;
    Ok(format!("{session}#{generations}"))
}
fn coverage_key(path: &str) -> String {
    format!("file-read:{}", digest(path.as_bytes()))
}

/// Count only retained reads of required versions in the active review packet.
pub(super) fn review_read_progress(
    db: &rusqlite::Connection,
    c: &Credential,
) -> CoreResult<Option<(i64, i64, u64)>> {
    let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
    let Some(assignment) = i
        .assignment
        .filter(|_| i.stage.as_deref() == Some("review"))
    else {
        return Ok(None);
    };
    let packet: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET'
         AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
            (&i.task, &assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, raw)) = packet else {
        return Ok(None);
    };
    let mut packet: Value = serde_json::from_str(&raw)?;
    lifecycle::completion::apply_review_read_policy(&mut packet["packet"]);
    let binding: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
         AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
            (&i.task, &assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((bound, binding)) = binding else {
        return Ok(None);
    };
    let binding: Value = serde_json::from_str(&binding)?;
    let current_packet = if binding["rebind"].is_number() {
        id > bound && packet["refreshed_from"].is_number()
    } else {
        id < bound && packet.get("refreshed_from").is_none()
    };
    if !current_packet {
        return Ok(None);
    }
    let mut covered = 0u64;
    let mut seen = std::collections::BTreeSet::new();
    let mut read = db.prepare(
        "SELECT result_json FROM runtime_requests WHERE
        task_id=? AND request_key=? AND actor=? AND operation='native_file_read'",
    )?;
    for file in packet["packet"]["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(path) = file["path"].as_str().filter(|path| seen.insert(*path)) else {
            continue;
        };
        if file["required"] == false || !file["current_sha256"].is_string() {
            continue;
        }
        let receipt: Option<String> = read
            .query_row((&i.task, coverage_key(path), &c.channel_id), |r| r.get(0))
            .optional()?;
        let Some(raw) = receipt else { continue };
        let receipt: Value = serde_json::from_str(&raw)?;
        if receipt["sha256"] != file["current_sha256"]
            || receipt["observed"] != true
            || (lifecycle::completion::property_only_receipt(&receipt)
                && file["review_content"] != "sensitive_properties")
        {
            continue;
        }
        // A newly complete line outweighs its formerly partial prefix.
        covered += receipt["lines"]
            .as_array()
            .map_or(0, |lines| lines.len() as u64)
            * (1 << 32);
        covered += receipt["partial_lines"]
            .as_object()
            .into_iter()
            .flat_map(|lines| lines.values())
            .filter_map(Value::as_u64)
            .sum::<u64>();
        covered += u64::from(receipt["complete"] == true);
    }
    Ok(Some((id, bound, covered)))
}

#[cfg(test)]
pub(super) fn changed_plan_inputs(
    db: &rusqlite::Connection,
    root: &Path,
    task: &str,
    actor: &str,
    binding: Option<&Value>,
) -> CoreResult<Vec<String>> {
    let snapshot = plan_snapshot(db, task, actor, &PlanScope::default(), binding)?;
    Ok(scan_plan_inputs(&snapshot, root)?
        .1
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

#[derive(PartialEq)]
struct PlanReceipt {
    path: String,
    row: i64,
    actor: String,
    key: String,
    hash: String,
    raw: String,
}

pub(super) struct PlanInputs {
    snapshot: PlanSnapshot,
    scope: PlanScope,
    binding: Option<Value>,
    entries: Vec<(String, EntryStamp)>,
    changed: Vec<(String, &'static str)>,
}

#[derive(Default)]
struct PlanScope {
    paths: std::collections::BTreeSet<String>,
    scopes: std::collections::BTreeSet<String>,
}

impl PlanScope {
    fn from_plan(plan: &Value) -> Self {
        let mut scope = Self::default();
        for node in plan["tasks"].as_array().into_iter().flatten() {
            for entry in node["scope"].as_array().into_iter().flatten() {
                if let Some(path) = entry
                    .as_str()
                    .filter(|path| !matches!(*path, "." | "**" | "**/*") && safe(path).is_ok())
                {
                    scope.scopes.insert(path.to_owned());
                }
            }
            for entry in node["context"]["files"].as_array().into_iter().flatten() {
                if let Some(path) = entry["path"].as_str().filter(|path| safe(path).is_ok()) {
                    scope.paths.insert(path.to_owned());
                }
            }
        }
        // The verification contract remains literal argv. A path argument is
        // an exact reference, including common --option=path and ./path forms.
        for command in plan["verification"].as_array().into_iter().flatten() {
            for arg in command
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let path = if arg.starts_with("--") {
                    let Some((_, value)) = arg.split_once('=') else {
                        continue;
                    };
                    value
                } else {
                    arg
                };
                let path = path
                    .strip_prefix("./")
                    .unwrap_or(path)
                    .trim_end_matches('/');
                if path != "." && safe(path).is_ok() {
                    scope.paths.insert(path.to_owned());
                }
            }
        }
        scope
    }

    fn covers(&self, path: &str) -> bool {
        self.paths.contains(path)
            || self
                .scopes
                .iter()
                .any(|scope| cortex_core::scheduler::policy::scope_covers(scope, path))
    }

    fn candidate_paths(&self, exact_keys: &std::collections::BTreeMap<String, &str>) -> String {
        let prefixes: std::collections::BTreeSet<_> = self
            .scopes
            .iter()
            .map(|scope| {
                let end = scope.find(['*', '?']).unwrap_or(scope.len());
                &scope[..end]
            })
            .collect();
        json!({"paths": self.paths, "prefixes": prefixes, "keys": exact_keys.keys().collect::<Vec<_>>()}).to_string()
    }
}

#[derive(PartialEq)]
struct PlanSnapshot {
    revision: i64,
    state: String,
    turn: Option<(i64, String)>,
    receipts: Vec<PlanReceipt>,
}

fn last_planning_turn(
    db: &rusqlite::Connection,
    task: &str,
    actor: &str,
) -> CoreResult<Option<(i64, String)>> {
    Ok(db.query_row(
        "SELECT id,created_at FROM runtime_events WHERE task_id=? AND type='NATIVE_TURN_SETTLED'
         AND json_extract(payload_json,'$.channel_id')=? ORDER BY id DESC LIMIT 1",
        (task, actor), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?)
}

#[derive(PartialEq)]
enum EntryStamp {
    Present([u64; 8]),
    Missing,
    Unobservable,
}

fn entry_stamp(entry: &CoreResult<fs::Metadata>) -> EntryStamp {
    match entry {
        Ok(meta) => EntryStamp::Present(file_identity(meta)),
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => EntryStamp::Missing,
        Err(_) => EntryStamp::Unobservable,
    }
}

pub(super) async fn prepare_plan_inputs(
    executor: &cortex_core::store::executor::StoreExecutor,
    credential: Credential,
    root: std::path::PathBuf,
    binding: Option<Value>,
    key: String,
    plan: &Value,
) -> CoreResult<Option<(Identity, PlanInputs)>> {
    let scope = PlanScope::from_plan(plan);
    let snapshot = executor.read(move |db| {
        let actor = &credential.channel_id;
        let i = channels::authenticate(db, actor, credential.secret(), true)?;
        if i.role != "coordinator" {
            return Err(CoreError::Refused("tool_refused"));
        }
        let replay: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
            (&i.task, actor, key),
            |r| r.get(0),
        )?;
        if replay {
            return Ok(None);
        }
        let snapshot = plan_snapshot(db, &i.task, actor, &scope, binding.as_ref())?;
        Ok(Some((i, snapshot, scope, binding)))
    })?
    .await
    .map_err(|_| CoreError::Refused("native_host_closed"))??;
    let Some((identity, snapshot, scope, binding)) = snapshot else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        let (entries, changed) = scan_plan_inputs(&snapshot, &root)?;
        let inputs = PlanInputs {
            snapshot,
            scope,
            binding,
            entries,
            changed,
        };
        Ok(Some((identity, inputs)))
    })
    .await
    .map_err(|_| CoreError::Refused("native_host_closed"))?
}

fn plan_snapshot(
    db: &rusqlite::Connection,
    task: &str,
    actor: &str,
    scope: &PlanScope,
    binding: Option<&Value>,
) -> CoreResult<PlanSnapshot> {
    let (revision, state) = db.query_row(
        "SELECT revision,state FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?;
    let turn = last_planning_turn(db, task, actor)?;
    let turn_id = turn.as_ref().map_or(0, |(id, _)| *id);
    let settled_at = turn.as_ref().map(|(_, at)| at.as_str());
    let mut query = db.prepare(
            "WITH candidates AS (
             SELECT r.request_key,r.digest,r.result_json,r.rowid,r.actor,c.issued_at,
               (c.role='coordinator' AND c.channel_id=?2 AND CASE
                 WHEN json_type(r.result_json,'$.planning_turn')='integer'
                   THEN json_extract(r.result_json,'$.planning_turn')>=?4
                 WHEN json_type(r.result_json,'$.planning_turn') IS NOT NULL THEN 1
                 ELSE coalesce(julianday(json_extract(r.result_json,'$.observed_at'))>=julianday(?5),1)
               END) AS fresh,
               (c.role='worker' AND n.revision=?3) AS planner
             FROM trusted_channels c
             JOIN runtime_requests r ON r.task_id=c.task_id AND r.actor=c.channel_id
             LEFT JOIN delegation_provisioning p ON c.role='worker' AND p.task_id=c.task_id
               AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
               AND p.owner_epoch=c.owner_epoch AND p.idempotency_key=c.assignment_id
             LEFT JOIN runtime_nodes n ON n.task_id=p.task_id AND n.assignment_ref=c.assignment_id
               AND p.role_id=n.role AND n.stage='execution' AND n.status='completed'
               AND n.result_json IS NOT NULL
             WHERE c.task_id=?1 AND r.operation='native_file_read'
               AND (c.role='coordinator' OR (c.role='worker'
                 AND json_extract(r.result_json,'$.planning_observation')=1
                 AND n.node_id IS NOT NULL)))
             SELECT request_key,digest,result_json,rowid,actor,fresh,coalesce(planner,0)
             FROM candidates
             WHERE fresh OR planner
                OR json_extract(result_json,'$.path') IN (SELECT value FROM json_each(?6,'$.paths'))
                OR request_key IN (SELECT value FROM json_each(?6,'$.keys'))
                OR EXISTS(SELECT 1 FROM json_each(?6,'$.prefixes')
                     WHERE substr(json_extract(result_json,'$.path'),1,length(value))=value
                        OR value='')
             ORDER BY fresh DESC,coalesce(planner,0) DESC,
                      coalesce(json_extract(result_json,'$.observed_at'),issued_at) DESC,
                      (actor=?2) DESC,issued_at DESC,rowid DESC",
        )?;
    let exact_keys = scope
        .paths
        .iter()
        .chain(
            scope
                .scopes
                .iter()
                .filter(|path| !path.contains(['*', '?'])),
        )
        .map(|path| (coverage_key(path), path.as_str()))
        .collect();
    let paths = scope.candidate_paths(&exact_keys);
    let mut candidates = query.query((task, actor, revision, turn_id, settled_at, paths))?;
    let mut receipts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(row) = candidates.next()? {
        let raw: String = row.get(2)?;
        let receipt: Value = serde_json::from_str(&raw)?;
        if receipt.get("checkout") != binding {
            continue;
        }
        let key: String = row.get(0)?;
        let fresh: bool = row.get(5)?;
        let planner: bool = row.get(6)?;
        // A declared exact path can also name an older hash-only receipt.
        let Some(path) = receipt["path"]
            .as_str()
            .or_else(|| exact_keys.get(&key).copied())
        else {
            if (fresh || planner) && receipt["planning_observation"] == true {
                return Err(CoreError::Refused("plan_inputs_snapshot_changed"));
            }
            continue;
        };
        if !(fresh || planner || scope.covers(path)) {
            continue;
        }
        if coverage_key(path) != key
            || safe(path).is_err()
            || (fresh
                && receipt
                    .get("planning_turn")
                    .is_some_and(|bound| bound.as_i64() != Some(turn_id)))
        {
            return Err(CoreError::Refused("plan_inputs_snapshot_changed"));
        }
        if seen.insert(key.clone()) {
            receipts.push(PlanReceipt {
                path: path.to_owned(),
                key,
                hash: row.get(1)?,
                raw,
                row: row.get(3)?,
                actor: row.get(4)?,
            });
        }
    }
    Ok(PlanSnapshot {
        revision,
        state,
        turn,
        receipts,
    })
}

fn scan_plan_inputs(
    snapshot: &PlanSnapshot,
    root: &Path,
) -> CoreResult<(Vec<(String, EntryStamp)>, Vec<(String, &'static str)>)> {
    const REHASH_BYTES: u64 = 512 * 1024 * 1024;
    let mut entries = Vec::new();
    let mut changed = Vec::new();
    let mut remaining_bytes = REHASH_BYTES;
    for PlanReceipt {
        path, hash, raw, ..
    } in &snapshot.receipts
    {
        let receipt: Value = serde_json::from_str(raw)?;
        let current = plan_entry_metadata(root, path);
        entries.push((path.to_owned(), entry_stamp(&current)));
        if let Some(reason) = plan_input_change(
            root,
            path,
            current,
            hash,
            &receipt["file_identity"],
            &receipt["listing"],
            &mut remaining_bytes,
        ) {
            changed.push((path.to_owned(), reason));
        }
    }
    changed.sort();
    Ok((entries, changed))
}

#[cfg(test)]
fn plan_input_matches(
    root: &Path,
    path: &str,
    hash: &str,
    identity: &Value,
    remaining_bytes: &mut u64,
) -> bool {
    plan_input_change(
        root,
        path,
        plan_entry_metadata(root, path),
        hash,
        identity,
        &Value::Null,
        remaining_bytes,
    )
    .is_none()
}

/// None while a retained planning observation still holds; otherwise why not. A file
/// is `changed`; a directory names its reason (`directory_listing_changed`,
/// `directory_listing_unbound`, `not_a_directory` or `directory_unobservable`).
fn plan_input_change(
    root: &Path,
    path: &str,
    current: CoreResult<fs::Metadata>,
    hash: &str,
    identity: &Value,
    listing: &Value,
    remaining_bytes: &mut u64,
) -> Option<&'static str> {
    const FILE_REHASH_BYTES: u64 = 64 * 1024 * 1024;
    if hash == "directory" {
        return match current
            .and_then(|meta| directory_input_change(root, path, meta, identity, listing))
        {
            Ok(change) => change,
            Err(CoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Some("not_a_directory")
            }
            Err(_) => Some("directory_unobservable"),
        };
    }
    let read = || -> CoreResult<bool> {
        let current = current?;
        let current_identity = file_identity(&current);
        let retained = serde_json::from_value::<[u64; 8]>(identity.clone()).ok();
        if hash == "absent" || !current.is_file() {
            return Ok(false);
        }
        if retained == Some(current_identity) {
            return Ok(true);
        }
        let limit = FILE_REHASH_BYTES.min(*remaining_bytes);
        if current.len() > limit {
            return Ok(false);
        }
        let (folder, name) = parent(root, path)?;
        let file = openat(&folder, &name, libc::O_RDONLY)?;
        let before = file.metadata()?;
        if file_identity(&before) != current_identity {
            return Ok(false);
        }
        let mut observed = Sha256::new();
        *remaining_bytes = remaining_bytes.saturating_sub(current.len());
        let copied = std::io::copy(&mut (&file).take(current.len()), &mut observed)?;
        let after = plan_entry_metadata(root, path)?;
        Ok(copied == current.len()
            && current_identity == file_identity(&after)
            && current_identity == file_identity(&file.metadata()?)
            && format!("{:x}", observed.finalize()) == hash)
    };
    let matches = match read() {
        Ok(matches) => matches,
        Err(CoreError::Io(error)) => {
            hash == "absent" && error.kind() == std::io::ErrorKind::NotFound
        }
        Err(_) => false,
    };
    (!matches).then_some("changed")
}

/// The visible entries of an open directory, normalized: only names a project path
/// may carry, sorted.
fn directory_listing(held: &File) -> CoreResult<Vec<String>> {
    let mut entries = fs::read_dir(format!("/proc/self/fd/{}", held.as_raw_fd()))?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.retain(|s| safe(s).is_ok());
    entries.sort();
    Ok(entries)
}

/// The identity of one received directory page: its 1-based start, its entry count,
/// the directory's total and the digest of the exact entries. A page that is not the
/// whole listing says so with `complete: false`.
fn listing_identity(offset: usize, page: &[String], total: usize) -> CoreResult<Value> {
    Ok(json!({"offset":offset,"count":page.len(),"total":total,
        "complete":offset == 1 && page.len() == total,
        "sha256":digest(&serde_json::to_vec(page)?)}))
}

/// Why a retained directory observation no longer holds, or None while the listing
/// the reader received is still the directory's listing. Changed metadata alone
/// (modification time, change time, size) never invalidates it.
fn directory_input_change(
    root: &Path,
    path: &str,
    current: fs::Metadata,
    identity: &Value,
    listing: &Value,
) -> CoreResult<Option<&'static str>> {
    if !current.is_dir() {
        return Ok(Some("not_a_directory"));
    }
    let retained = serde_json::from_value::<[u64; 8]>(identity.clone()).ok();
    if retained.is_none_or(|old| old == file_identity(&current)) {
        return Ok(None);
    }
    let (Some(offset), Some(count), Some(total), Some(hash)) = (
        listing["offset"].as_u64(),
        listing["count"].as_u64(),
        listing["total"].as_u64(),
        listing["sha256"].as_str(),
    ) else {
        // An observation retained before directory reads bound their listing.
        return Ok(Some("directory_listing_unbound"));
    };
    let held = if path == "." {
        File::open(root)?
    } else {
        let (folder, name) = parent(root, path)?;
        openat(&folder, &name, libc::O_RDONLY | libc::O_DIRECTORY)?
    };
    let entries = directory_listing(&held)?;
    if file_identity(&held.metadata()?) != file_identity(&current) {
        return Ok(Some("directory_unobservable"));
    }
    let start = usize::try_from(offset.max(1) - 1).unwrap_or(usize::MAX);
    let page: Vec<&String> = entries
        .iter()
        .skip(start)
        .take(usize::try_from(count).unwrap_or(usize::MAX))
        .collect();
    Ok((entries.len() as u64 != total
        || page.len() as u64 != count
        || digest(&serde_json::to_vec(&page)?) != hash)
        .then_some("directory_listing_changed"))
}

fn plan_entry_metadata(root: &Path, path: &str) -> CoreResult<fs::Metadata> {
    if path == "." {
        return Ok(root.symlink_metadata()?);
    }
    let (folder, name) = parent(root, path)?;
    Ok(openat(&folder, &name, libc::O_PATH)?.metadata()?)
}

/// Check the proposal's inputs; a stale set is retained as owed for any
/// replacement coordinator and answered with the refusal, a fresh one settles it.
pub(super) fn commit_plan_inputs(
    db: &rusqlite::Connection,
    root: &Path,
    identity: &Identity,
    actor: &str,
    prepared: Option<(Identity, PlanInputs)>,
) -> CoreResult<Option<Value>> {
    let task = &identity.task;
    let (expected, inputs) = prepared.ok_or(CoreError::Refused("plan_inputs_snapshot_changed"))?;
    if &expected != identity
        || inputs.snapshot
            != plan_snapshot(db, task, actor, &inputs.scope, inputs.binding.as_ref())?
        || inputs
            .entries
            .iter()
            .any(|(path, stamp)| entry_stamp(&plan_entry_metadata(root, path)) != *stamp)
    {
        // Never waive a race as exhausted stale inputs or settle an outdated set.
        return Err(CoreError::Refused("plan_inputs_snapshot_changed"));
    }
    settle_plan_inputs(db, task, inputs.changed)
}

fn settle_plan_inputs(
    db: &rusqlite::Connection,
    task: &str,
    changed: Vec<(String, &'static str)>,
) -> CoreResult<Option<Value>> {
    if changed.is_empty() {
        cortex_core::recovery_context::clear_owed_plan_inputs(db, task)?;
        return Ok(None);
    }
    if cortex_core::recovery_context::waive_exhausted_owed_plan_inputs(db, task)? {
        return Ok(None);
    }
    let total = changed.len();
    let (listed, reply) = stale_plan_inputs_reply(changed);
    cortex_core::recovery_context::record_owed_plan_inputs(db, task, &listed, total)?;
    Ok(Some(reply))
}

#[cfg(test)]
pub(super) fn changed_plan_inputs_reply(paths: Vec<String>) -> Value {
    stale_plan_inputs_reply(paths.into_iter().map(|p| (p, "changed")).collect()).1
}

/// The `plan_inputs_changed` refusal. A stale directory is also named in
/// `directories` with why its listing observation no longer holds.
fn stale_plan_inputs_reply(mut stale: Vec<(String, &'static str)>) -> (Vec<String>, Value) {
    // Limit both recovery work and the repeated path data in the text and
    // structured replies. Keep at least one whole path to guarantee progress.
    const MAX_PATHS: usize = 128;
    const PATH_BYTES: usize = 8 * 1024;
    let total = stale.len();
    stale.truncate(MAX_PATHS);
    let mut remaining = PATH_BYTES;
    for (index, (path, _)) in stale.iter().enumerate() {
        let bytes = json!(path).to_string().len();
        if bytes > remaining {
            stale.truncate(index.max(1));
            break;
        }
        remaining -= bytes;
    }
    let paths: Vec<String> = stale.iter().map(|(p, _)| p.clone()).collect();
    let directories: Vec<Value> = stale
        .iter()
        .filter(|(_, reason)| *reason != "changed")
        .map(|(path, reason)| json!({"path":path,"reason":reason}))
        .collect();
    let batches = cortex_core::recovery_context::plan_input_read_batches(&paths);
    let mut value = json!({"code":"plan_inputs_changed","recorded":false,"paths":paths,"total":total,
        "read_batches":batches,"more_paths_not_listed":total - paths.len(),
        "message":"The proposal uses observations that have changed or cannot be confirmed. Read the listed paths with read_batch using read_batches, or with project_read. Keep the existing proposal and update only the parts affected by the new observations before resubmitting."});
    if !directories.is_empty() {
        value["directories"] = json!(directories);
        value["directory_message"] = json!("Each entry of directories is a directory whose planning observation no longer holds. directory_listing_changed: its visible entries now differ from the listing you read (an entry was added, removed or renamed), so read it again and revise the plan for those entries. directory_listing_unbound: your read predates listing-bound observations and the directory's metadata changed; one fresh read binds its listing. not_a_directory or directory_unobservable: the path is gone, is no longer a directory or cannot be read. A metadata-only change (modification time) with the same visible entries never makes a directory stale.");
    }
    let reply = json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true});
    (paths, reply)
}
fn coverage(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    hash: &str,
    binding: Option<&Value>,
) -> CoreResult<Value> {
    Ok(read_state(store, i, c, path, binding)?
        .filter(|v| {
            v["sha256"] == hash
                && !(i.stage.as_deref() == Some("review")
                    && lifecycle::completion::property_only_receipt(v))
        })
        .unwrap_or(json!({"sha256":hash,"lines":[],"complete":false})))
}
pub(super) fn read_state(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    binding: Option<&Value>,
) -> CoreResult<Option<Value>> {
    let old: Option<String> = store.read(|db| Ok(db.query_row(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key=? AND actor=? AND operation='native_file_read'",
        (&i.task, coverage_key(path), &c.channel_id), |r| r.get(0)).optional()?))?;
    let value: Option<Value> = old.map(|s| serde_json::from_str(&s)).transpose()?;
    Ok(value.filter(|v| v.get("checkout") == binding))
}
fn require_read(state: Option<&Value>, hash: &str, complete: bool) -> CoreResult<()> {
    if state.is_none() || (complete && state.unwrap()["complete"] != true) {
        return Err(CoreError::Refused(if complete {
            "gateway_complete_read_required"
        } else {
            "gateway_read_required"
        }));
    }
    if state.unwrap()["sha256"] != hash {
        return Err(CoreError::Refused("gateway_stale_read"));
    }
    Ok(())
}
fn file_error(code: &str) -> Value {
    let correction = match code {
        "gateway_read_required" | "gateway_complete_read_required" =>
            Some("Read the current target with project_read on this channel. For whole-file replacement, finish all pages (continue a truncated line with next_offset and next_column) and use full_content_sha256; a partial sha256 is identity only. Use project_edit for partial changes."),
        "gateway_stale_read" =>
            Some("Read the current target on this channel and rebuild the patch or replacement; never blindly retry a stale patch."),
        "gateway_write_conflict" =>
            Some("expected_sha256 must match the current bytes, or absent for creation. Read the current target and rebuild the proposal."),
        _ => None,
    };
    if let Some(correction) = correction {
        let correction = format!(
            "{correction} Nothing was changed. This is a correctable precondition, not an access refusal. No owner question or extra approval is needed under existing authority. Keyless failures may be re-proposed after correction; an explicit failed key needs a fresh key.");
        let expected = match code {
            "gateway_complete_read_required" => "a current complete read",
            "gateway_read_required" => "a prior text read",
            "gateway_stale_read" => "the content last read by this channel",
            _ => "the current SHA-256, or absent for creation",
        };
        let detail = json!({"error":code,"field":if code == "gateway_write_conflict" { "expected_sha256" } else { "path" },
            "expected":expected,"write_state":"rejected","message":correction,"correction":correction});
        json!({"content":[{"type":"text","text":detail.to_string()}],"isError":true,"structuredContent":detail})
    } else {
        json!({"content":[{"type":"text","text":code}],"isError":true})
    }
}
/// Coverage that a write's own receipt establishes: committed durably with it.
fn save_coverage(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    v: &Value,
    binding: Option<&Value>,
) -> CoreResult<()> {
    record_coverage(true, store, i, c, path, v, binding, || Ok(()))
}

/// Coverage that a read delivered. It is committed without waiting for an fsync
/// (`Store::write_relaxed`): visible to every reader at once, and made durable by
/// the next ordinary commit, which every decision that relies on coverage (a result
/// submission, a review verdict, a write) is. A power failure before that can lose
/// only the newest read receipts. The effect is fail-closed: the read is then
/// treated as not done and is asked for again, never claimed.
fn save_read_coverage(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    v: &Value,
    binding: Option<&Value>,
) -> CoreResult<()> {
    record_coverage(false, store, i, c, path, v, binding, || Ok(()))
}

fn save_verified_coverage(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    v: &Value,
    binding: Option<&Value>,
    verify: impl FnOnce() -> CoreResult<()>,
) -> CoreResult<()> {
    record_coverage(false, store, i, c, path, v, binding, verify)
}

#[allow(clippy::too_many_arguments)]
fn record_coverage(
    durable: bool,
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    v: &Value,
    binding: Option<&Value>,
    verify: impl FnOnce() -> CoreResult<()>,
) -> CoreResult<()> {
    let mut v = v.clone();
    let planning = planning_observation(i);
    if planning {
        v["path"] = json!(path);
        v["planning_observation"] = json!(true);
        v["observed_at"] = json!(cortex_core::now());
    }
    if let Some(binding) = binding {
        v["checkout"] = binding.clone();
    }
    v["observed"] = json!(true);
    let body = |db: &rusqlite::Transaction<'_>| {
        let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if &current != i {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        if planning && i.role == "coordinator" {
            v["planning_turn"] =
                json!(last_planning_turn(db, &i.task, &c.channel_id)?.map_or(0, |(id, _)| id));
        }
        verify()?;
        db.execute("INSERT INTO runtime_requests VALUES (?,?,?,'native_file_read',?,?) ON CONFLICT(task_id,actor,request_key) DO UPDATE SET digest=excluded.digest,result_json=excluded.result_json WHERE operation='native_file_read'",
            (&i.task,coverage_key(path),&c.channel_id,v["sha256"].as_str().unwrap_or("absent"),v.to_string()))?;
        Ok(())
    };
    if durable {
        store.write(body)
    } else {
        store.write_relaxed(body)
    }
}
fn planning_observation(i: &Identity) -> bool {
    i.role == "coordinator"
        || (i.role == "worker"
            && i.stage.as_deref() == Some("execution")
            && crate::native_engine_policy::read_only(i))
}
fn mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[255, 216, 255]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}
/// Largest image `project_read` delivers (the engines' own per-image limit).
pub(super) const IMAGE_LIMIT: usize = 5 * 1024 * 1024;
/// Largest PDF whose text `project_read` extracts.
const PDF_LIMIT: usize = 20 * 1024 * 1024;
fn is_pdf(b: &[u8]) -> bool {
    b.starts_with(b"%PDF-")
}
/// Text of a PDF through the host's `pdftotext` (bytes on stdin, no temporary
/// file). `Err` carries the reason shown to the model.
fn pdf_text(b: &[u8]) -> Result<String, &'static str> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("pdftotext")
        .args(["-layout", "-nopgbrk", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "pdftotext is not installed on this host")?;
    let mut stdin = child.stdin.take().ok_or("pdftotext did not start")?;
    let data = b.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let mut stdout = child.stdout.take().ok_or("pdftotext did not start")?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = (&mut stdout).take(8 * 1024 * 1024).read_to_end(&mut out);
        out
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let _ = writer.join();
    let out = reader.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => Ok(String::from_utf8_lossy(&out).into_owned()),
        Some(_) => Err("pdftotext could not read this PDF (damaged or encrypted)"),
        None => Err("pdftotext timed out"),
    }
}
/// One page of numbered lines within a byte budget: (text, lines shown, total lines).
fn page_lines(
    text: &str,
    start: usize,
    limit: usize,
    budget: usize,
    numbered: bool,
) -> (String, usize, usize) {
    let total = text.lines().count();
    let mut out = String::new();
    let mut shown = 0;
    for (n, line) in text.lines().enumerate().skip(start - 1).take(limit) {
        let line: String = line.chars().take(2000).collect();
        let row = if numbered {
            format!("{}\t{}\n", n + 1, line)
        } else {
            format!("{line}\n")
        };
        if out.len() + row.len() > budget {
            break;
        }
        out.push_str(&row);
        shown += 1;
    }
    (out, shown, total)
}
/// The reply of a PDF read: its extracted text (never the bytes), with a note
/// that the extraction is not the file and shows no page image.
fn pdf_reply(args: &Value, mut meta: Value, b: &[u8], budget: usize) -> CoreResult<Value> {
    if b.len() > PDF_LIMIT {
        return Err(CoreError::Refused("file_too_large"));
    }
    meta["mime"] = json!("application/pdf");
    let start = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(2000).clamp(1, 2000) as usize;
    match pdf_text(b) {
        Ok(t) => {
            let (out, shown, total) = page_lines(
                &t,
                start,
                limit,
                budget,
                args["line_numbers"].as_bool().unwrap_or(true),
            );
            let next = if start - 1 + shown < total {
                json!(start + shown)
            } else {
                Value::Null
            };
            meta["pdf_text"] = json!(true);
            meta["note"] = json!("This is text extracted from the PDF (pdftotext), not the PDF itself: figures, scans and page layout are not visible to you. Follow next_offset for more.");
            meta["content"] = json!(out);
            meta["total_lines"] = json!(total);
            meta["next_offset"] = next;
        }
        Err(reason) => {
            meta["binary"] = json!(true);
            meta["pdf_text"] = json!(false);
            meta["note"] = json!(format!(
                "The PDF text could not be extracted: {reason}. Only its identity is returned."
            ));
        }
    }
    Ok(crate::native_sources::reply(meta))
}
/// One regular file read, bracketed by an exact channel and checkout binding.
pub(super) struct ProjectRead {
    pub(super) authority: Identity,
    pub(super) root: std::path::PathBuf,
    pub(super) path: String,
    pub(super) binding: Option<Value>,
    pub(super) file: CoreResult<PreparedRead>,
}

impl ProjectRead {
    /// Keep authority failures separate from a particular file's tool error.
    pub(super) fn deliver(
        self,
        store: &Store,
        i: &Identity,
        c: &Credential,
        args: &Value,
        batched: bool,
    ) -> CoreResult<CoreResult<Value>> {
        if i != &self.authority {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        if self.binding.is_some() && checkout_binding(store, i)? != self.binding {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        if args["path"].as_str() != Some(self.path.as_str()) {
            return Err(CoreError::Refused("project_context_conflict"));
        }
        Ok(self.file.and_then(|file| {
            file.deliver(
                store,
                i,
                c,
                args,
                batched,
                &self.root,
                self.binding.as_ref(),
            )
        }))
    }
}

/// Only ordinary small files use concurrent I/O. Other entries retain the
/// ordinary handler, including directories, absent paths and hard links.
pub(super) struct PreparedRead {
    folder: File,
    entry: File,
    identity: [u64; 8],
    bytes: Vec<u8>,
    hash: String,
}

pub(super) fn read_dependency_file(
    store: &Store,
    db: &rusqlite::Connection,
    identity: &Identity,
    args: &Value,
) -> CoreResult<Value> {
    let path = text(args, "path")?;
    let wait = text(args, "wait_id")?;
    safe(path)?;
    let unavailable = || CoreError::Refused("dependency_result_file_unavailable");
    if path == "." || protected(store.key().checkout_root(), path).is_some() {
        return Err(unavailable());
    }
    let (root, expected) = cortex_core::workspace::worktrees::assignments::dependency_file_binding(
        store, db, identity, wait, path,
    )?;
    let root = root.as_path();
    let file =
        PreparedRead::capture(root, &open_project_root(root)?, path)?.ok_or_else(unavailable)?;
    if file.hash != expected {
        return Err(CoreError::Refused("dependency_result_file_changed"));
    }
    let value = std::str::from_utf8(&file.bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(unavailable)?;
    let start = args["offset"].as_u64().unwrap_or(0) as usize;
    if !value.is_char_boundary(start) {
        return Err(CoreError::Refused("invalid_arguments"));
    }
    // Bound serialized text as well as file bytes, including JSON escapes.
    let mut end = (start + 2000).min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    file.validate(root, path)?;
    Ok(json!({"wait_id":wait,"path":path,"sha256":file.hash,
        "offset":start,"next_offset":(end < value.len()).then_some(end),
        "encoding":"utf-8","text":&value[start..end]}))
}

impl PreparedRead {
    pub(super) fn capture(root: &Path, folder: &File, path: &str) -> CoreResult<Option<Self>> {
        const MAX_BYTES: u64 = 1024 * 1024;
        safe(path)?;
        let entry = match openat(folder, path, libc::O_PATH) {
            Ok(entry) => entry,
            Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let m = entry.metadata()?;
        if !m.is_file() || m.nlink() != 1 || m.len() > MAX_BYTES {
            return Ok(None);
        }
        let identity = file_identity(&m);
        // Open the pinned regular inode, never an entry substituted after the check.
        let file = File::open(format!("/proc/self/fd/{}", entry.as_raw_fd()))?;
        let mut bytes = Vec::new();
        (&file).take(m.len() + 1).read_to_end(&mut bytes)?;
        if m.len() != bytes.len() as u64 || identity != file_identity(&file.metadata()?) {
            return Err(CoreError::Refused(
                "project_unobservable_changed_while_reading",
            ));
        }
        let hash = digest(&bytes);
        let prepared = Self {
            folder: folder.try_clone()?,
            entry,
            identity,
            bytes,
            hash,
        };
        prepared.validate(root, path)?;
        Ok(Some(prepared))
    }

    fn validate(&self, root: &Path, path: &str) -> CoreResult<()> {
        let changed = || CoreError::Refused("project_unobservable_changed_while_reading");
        let folder = open_project_root(root).map_err(|_| changed())?;
        let metadata = folder.metadata().map_err(|_| changed())?;
        let pinned = self.folder.metadata().map_err(|_| changed())?;
        if (metadata.dev(), metadata.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(changed());
        }
        let current = openat(&folder, path, libc::O_PATH)
            .and_then(|entry| Ok(entry.metadata()?))
            .map_err(|_| changed())?;
        let observed = self.entry.metadata().map_err(|_| changed())?;
        if current.nlink() != 1
            || self.identity != file_identity(&current)
            || self.identity != file_identity(&observed)
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn deliver(
        self,
        store: &Store,
        i: &Identity,
        c: &Credential,
        args: &Value,
        batched: bool,
        root: &Path,
        binding: Option<&Value>,
    ) -> CoreResult<Value> {
        let path = text(args, "path")?;
        let verify = || self.validate(root, path);
        verify()?;
        render_file_read(
            store,
            i,
            c,
            args,
            batched,
            binding,
            &self.bytes,
            &self.hash,
            planning_observation(i).then_some(self.identity),
            verify,
        )
    }
}

fn read(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
) -> CoreResult<Value> {
    read_at(
        store,
        i,
        c,
        args,
        batched,
        store.key().checkout_root(),
        None,
    )
}

fn read_at(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
    root: &Path,
    binding: Option<&Value>,
) -> CoreResult<Value> {
    let path = text(args, "path")?;
    safe(path)?;
    let credential = crate::native_engine_policy::credential_file(path)
        && !(i.stage.as_deref() == Some("review") && review_template(path));
    if i.stage.as_deref() == Some("review") && credential && args["metadata_only"] != true {
        return Err(CoreError::Refused("credential_review_metadata_required"));
    }
    // Credential files can participate in review without exposing their bytes.
    // The caller may request a property-only observation; the receipt is still
    // bound to the exact file hash, but contains names and boolean state only.
    if args["metadata_only"] == true {
        if !credential {
            return Err(CoreError::Refused("metadata_only_requires_credential_file"));
        }
        let folder = open_project_root(root)?;
        let prepared = PreparedRead::capture(root, &folder, path)?
            .ok_or(CoreError::Refused("file_missing_or_too_large"))?;
        prepared.validate(root, path)?;
        let identity = planning_observation(i).then_some(prepared.identity);
        let bytes = &prepared.bytes;
        let requested = args["property_names"].as_array();
        let mut selected = Vec::new();
        if let Some(items) = requested {
            if items.is_empty() || items.len() > 256 {
                return Err(CoreError::Refused("invalid_arguments"));
            }
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(CoreError::Refused("invalid_arguments"));
                };
                if name.is_empty()
                    || name.len() > 256
                    || !name.bytes().enumerate().all(|(index, b)| {
                        b == b'_'
                            || b.is_ascii_alphanumeric() && (index > 0 || b.is_ascii_alphabetic())
                    })
                {
                    return Err(CoreError::Refused("invalid_arguments"));
                }
                if !selected.iter().any(|known: &String| known == name) {
                    selected.push(name.to_owned());
                }
            }
        }
        let has_properties = !selected.is_empty();
        let mut names = std::collections::BTreeSet::new();
        let mut multiline_quote: Option<u8> = None;
        let text = if !has_properties {
            None
        } else {
            Some(
                std::str::from_utf8(bytes)
                    .map_err(|_| CoreError::Refused("credential_properties_not_text"))?,
            )
        };
        for line in text.into_iter().flat_map(str::lines) {
            let line = line.trim();
            if let Some(quote) = multiline_quote {
                if line.as_bytes().last() == Some(&quote)
                    && !(line.as_bytes().get(line.len().saturating_sub(2)) == Some(&b'\\'))
                {
                    multiline_quote = None;
                }
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((name, _)) = line.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if !name.is_empty()
                && name.bytes().enumerate().all(|(index, b)| {
                    b == b'_' || b.is_ascii_alphanumeric() && (index > 0 || b.is_ascii_alphabetic())
                })
            {
                names.insert(name.to_owned());
            }
            let value = line
                .split_once('=')
                .map(|(_, value)| value.trim())
                .unwrap_or_default();
            if let Some(quote) = value
                .as_bytes()
                .first()
                .copied()
                .filter(|q| *q == b'"' || *q == b'\'')
            {
                let unescaped = value
                    .as_bytes()
                    .windows(2)
                    .filter(|pair| pair[1] == quote && pair[0] != b'\\')
                    .count();
                if unescaped == 0 {
                    multiline_quote = Some(quote);
                }
            }
        }
        let properties: Vec<Value> = selected
            .into_iter()
            .map(|name| json!({"name":name,"present":names.contains(&name)}))
            .collect();
        let hash = digest(&bytes);
        let receipt = json!({"path":path,"sha256":hash,"size_bytes":bytes.len(),
            "complete":true,"content":"sensitive_properties","sensitive_properties":true,
            "metadata_only":true,"file_kind":if !has_properties && std::str::from_utf8(bytes).is_err() { "binary" } else { "text" },
            "values_exposed":false,"property_check_complete":!properties.is_empty(),
            "limitations":["multiline_values_not_verified"],"properties":properties,"file_identity":identity});
        save_verified_coverage(store, i, c, path, &receipt, binding, || {
            // Revalidate the pinned inode immediately before recording the
            // coverage receipt. A replacement cannot turn into a valid read.
            prepared.validate(root, path)
        })?;
        return Ok(crate::native_sources::reply(
            json!({"path":path,"sha256":hash,
            "size_bytes":bytes.len(),"sensitive_properties":true,"values_exposed":false,
            "file_kind":receipt["file_kind"],
            "property_check_complete":receipt["property_check_complete"],
            "limitations":receipt["limitations"],"properties":receipt["properties"]}),
        ));
    }
    let at = root.join(path);
    // Descriptor traversal is used for files; never read through a directory alias.
    let mut current = root.to_path_buf();
    if path != "." {
        for part in path.split('/') {
            current.push(part);
            match current.symlink_metadata() {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(CoreError::Refused("symlink_refused"))
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let v = json!({"exists":false,"path":path,"sha256":"absent","parent_exists":at.parent().is_some_and(Path::is_dir)});
                    save_read_coverage(
                        store,
                        i,
                        c,
                        path,
                        &json!({"sha256":"absent","complete":true}),
                        binding,
                    )?;
                    return Ok(crate::native_sources::reply(v));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    let start = args["offset"].as_u64().unwrap_or(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
    if at.is_dir() {
        let held = if path == "." {
            File::open(root)?
        } else {
            let (folder, name) = parent(root, path)?;
            openat(&folder, &name, libc::O_RDONLY | libc::O_DIRECTORY)?
        };
        let identity = planning_observation(i)
            .then(|| held.metadata().map(|m| file_identity(&m)))
            .transpose()?;
        let entries = directory_listing(&held)?;
        let total = entries.len();
        let mut selected = Vec::new();
        for entry in entries.into_iter().skip(start - 1).take(limit) {
            selected.push(entry);
            if serde_json::to_vec(&selected)?.len() > 8000 {
                selected.pop();
                break;
            }
        }
        let result = json!({"path":path,"entries":selected,"total_entries":total,
            "next_offset":if start-1+selected.len()<total{json!(start+selected.len())}else{Value::Null}});
        if let Some(identity) = identity.filter(|_| {
            !batched
                || serde_json::to_vec(&result)
                    .is_ok_and(|b| b.len() <= crate::native_batch::ITEM_BYTES)
        }) {
            if identity != file_identity(&plan_entry_metadata(root, path)?) {
                return Err(CoreError::Refused(
                    "project_unobservable_changed_while_reading",
                ));
            }
            // The planning observation is the listing the reader received, so a later
            // metadata-only change (an entry created and removed again) keeps it valid.
            let listing = listing_identity(start, &selected, total)?;
            save_read_coverage(
                store,
                i,
                c,
                path,
                &json!({"sha256":"directory","file_identity":identity,"listing":listing}),
                binding,
            )?;
        }
        return Ok(crate::native_sources::reply(result));
    }
    let (folder, name) = parent(root, path)?;
    if let Some(reply) = read_streamed(store, i, c, args, batched, binding, &folder, &name)? {
        return Ok(reply);
    }
    let (b, _, identity) = read_project_entry(&folder, &name, planning_observation(i))?
        .ok_or(CoreError::Refused("file_missing"))?;
    render_file_read(
        store,
        i,
        c,
        args,
        batched,
        binding,
        &b,
        &digest(&b),
        identity,
        || Ok(()),
    )
}

/// One page of a regular text file without loading the rest of it. The whole-file
/// hash and line count (needed to bind the coverage) come from the content-hash
/// cache, or one streaming pass when the exact file state is new. `None` when the
/// bytes themselves are needed (an image): the caller then reads the whole entry.
#[allow(clippy::too_many_arguments)]
fn read_streamed(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
    binding: Option<&Value>,
    folder: &File,
    name: &str,
) -> CoreResult<Option<Value>> {
    let path = text(args, "path")?;
    let file = match openat(folder, name, libc::O_RDONLY) {
        Ok(f) => f,
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CoreError::Refused("file_missing"))
        }
        Err(e) => return Err(e),
    };
    let m = file.metadata()?;
    let template = i.stage.as_deref() == Some("review") && review_template(path);
    if !m.is_file() || (template && m.nlink() != 1) {
        return Err(CoreError::Refused("regular_unlinked_file_required"));
    }
    let head = stream::head(&file)?;
    // Keep template reads on this single checked descriptor, including non-text data.
    if !template && (mime(&head).is_some() || is_pdf(&head)) {
        return Ok(None);
    }
    let identity = file_identity(&m);
    let scan = stream::scan(&file, identity)?;
    let identity_kept = planning_observation(i).then_some(identity);
    // The entry must be the same file state before and after the bytes were observed.
    let verify = || {
        let now = |m: &fs::Metadata| file_identity(m);
        if now(&file.metadata()?) != identity
            || now(&openat(folder, name, libc::O_PATH)?.metadata()?) != identity
        {
            return Err(CoreError::Refused(
                "project_unobservable_changed_while_reading",
            ));
        }
        Ok(())
    };
    let meta = json!({"path":path,"sha256":scan.hash,"size_bytes":m.len()});
    if !scan.text {
        return binary_reply(
            store,
            i,
            c,
            path,
            meta,
            &scan.hash,
            identity_kept,
            binding,
            &verify,
        )
        .map(Some);
    }
    let start = args["offset"].as_u64().unwrap_or(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
    let budget = page_budget(batched, path);
    let mut weight = 0;
    let window = stream::window(&file, start.max(1) - 1, limit, |held, line| {
        page_window_full(&mut weight, held, line, budget)
    })?;
    verify()?;
    render_text_page(
        store,
        i,
        c,
        args,
        batched,
        binding,
        TextPage {
            hash: &scan.hash,
            size: m.len() as usize,
            total: scan.total_lines,
            window: window.into_iter().map(std::borrow::Cow::Owned).collect(),
            identity: identity_kept,
        },
        verify,
    )
    .map(Some)
}

#[allow(clippy::too_many_arguments)]
fn render_file_read(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
    binding: Option<&Value>,
    b: &[u8],
    hash: &str,
    identity: Option<[u64; 8]>,
    verify: impl Fn() -> CoreResult<()>,
) -> CoreResult<Value> {
    let path = text(args, "path")?;
    let start = args["offset"].as_u64().unwrap_or(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
    let mut meta = json!({"path":path,"sha256":hash,"size_bytes":b.len()});
    if let Some(mime) = mime(b) {
        if b.len() > IMAGE_LIMIT {
            return Err(CoreError::Refused("file_too_large"));
        }
        meta["mime"] = json!(mime);
        // A direct read delivers the image and is hash-bound coverage of its bytes.
        // A batch returns only image metadata, which grants neither write nor review
        // coverage. An unread changed image remains a review limit.
        if batched {
            meta["image_deferred"] = json!(true);
            return Ok(crate::native_sources::reply(meta));
        }
        save_verified_coverage(
            store,
            i,
            c,
            path,
            &json!({"sha256":hash,"lines":[],"complete":true,"content":"image","file_identity":identity}),
            binding,
            &verify,
        )?;
        meta["read_coverage_complete"] = json!(true);
        let mut r = crate::native_sources::reply(meta);
        r["content"].as_array_mut().unwrap().push(json!({"type":"image","mimeType":mime,"data":base64::engine::general_purpose::STANDARD.encode(b)}));
        return Ok(r);
    }
    if is_pdf(b) {
        let mut reply = pdf_reply(args, meta, b, page_budget(batched, path))?;
        // The extraction is not the file: coverage is identity-only, as for any binary.
        save_verified_coverage(
            store,
            i,
            c,
            path,
            &json!({"sha256":hash,"lines":[],"complete":true,"content":"binary","file_identity":identity}),
            binding,
            &verify,
        )?;
        reply["structuredContent"]["read_coverage_complete"] = json!(true);
        reply["content"] = json!([{"type":"text","text":reply["structuredContent"].to_string()}]);
        return Ok(reply);
    }
    // Bytes with no text to show (not UTF-8, or containing NUL) are returned by
    // identity only. That read is hash-bound coverage for a write precondition,
    // single or batched; a review treats such a changed file as having no
    // reviewable text (an `unverified` limit), never as reviewed.
    if std::str::from_utf8(b).map_or(true, |t| t.contains('\0')) {
        return binary_reply(store, i, c, path, meta, hash, identity, binding, &verify);
    }
    let text = std::str::from_utf8(b).expect("checked above");
    let (total, budget) = (count_lines(b), page_budget(batched, path));
    let offset = start.max(1) - 1;
    // Only the requested page is gathered: the line vector of the whole file is never built.
    let mut window = Vec::new();
    let mut weight = 0;
    for line in text.split_inclusive('\n').skip(offset).take(limit) {
        window.push(std::borrow::Cow::Borrowed(line));
        if page_window_full(&mut weight, window.len() - 1, line, budget) {
            break;
        }
    }
    render_text_page(
        store,
        i,
        c,
        args,
        batched,
        binding,
        TextPage {
            hash,
            size: b.len(),
            total,
            window,
            identity,
        },
        verify,
    )
}

/// Bytes with no text to show are returned by identity only (see `render_file_read`).
#[allow(clippy::too_many_arguments)]
fn binary_reply(
    store: &Store,
    i: &Identity,
    c: &Credential,
    path: &str,
    mut meta: Value,
    hash: &str,
    identity: Option<[u64; 8]>,
    binding: Option<&Value>,
    verify: &impl Fn() -> CoreResult<()>,
) -> CoreResult<Value> {
    meta["binary"] = json!(true);
    save_verified_coverage(
        store,
        i,
        c,
        path,
        &json!({"sha256":hash,"lines":[],"complete":true,"content":"binary","file_identity":identity}),
        binding,
        verify,
    )?;
    meta["read_coverage_complete"] = json!(true);
    Ok(crate::native_sources::reply(meta))
}

/// Number of lines `split_inclusive('\n')` yields.
fn count_lines(b: &[u8]) -> usize {
    let newlines = b.iter().filter(|byte| **byte == b'\n').count();
    newlines + usize::from(b.last().is_some_and(|last| *last != b'\n'))
}

/// The page byte budget of one text result (see `render_text_page`).
fn page_budget(batched: bool, path: &str) -> usize {
    if batched {
        crate::native_batch::ITEM_BYTES.saturating_sub(1200 + 2 * path.len())
    } else {
        8000
    }
}

/// A page ends within its budget, so lines after the one that carries the characters
/// a page can show (at most 2000 per line; the first line may be entered mid-way and
/// is not counted) past the budget are never needed. `held` is the index of `line`
/// in the window; true once the window holds enough.
fn page_window_full(weight: &mut usize, held: usize, line: &str, budget: usize) -> bool {
    if held > 0 {
        *weight += line.chars().take(2000).count();
    }
    *weight > budget
}

/// A text file prepared for one page: identity, size, line count and only the lines
/// from the requested offset on that a page can reach.
struct TextPage<'a> {
    hash: &'a str,
    size: usize,
    total: usize,
    window: Vec<std::borrow::Cow<'a, str>>,
    identity: Option<[u64; 8]>,
}

fn render_text_page(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
    binding: Option<&Value>,
    page: TextPage<'_>,
    verify: impl Fn() -> CoreResult<()>,
) -> CoreResult<Value> {
    let path = text(args, "path")?;
    let start = args["offset"].as_u64().unwrap_or(1) as usize;
    let TextPage {
        hash,
        size,
        total: total_lines,
        window,
        identity,
    } = page;
    let mut meta = json!({"path":path,"sha256":hash,"size_bytes":size});
    let state = coverage(store, i, c, path, hash, binding)?;
    // `column` continues the line at `offset` from that 1-based character, so a
    // line longer than one segment is returned whole across consecutive pages.
    // A caller that follows only `next_offset` (a script, a retry) repeats the page that
    // ended inside a long line forever. Without an explicit `column`, a line already
    // returned in part on this channel continues after the characters returned, so the
    // same call advances instead of repeating its result.
    let resumed = if args["column"].is_null() {
        state["partial_lines"][start.to_string()]
            .as_u64()
            .filter(|prefix| *prefix > 0)
            .map(|prefix| prefix as usize + 1)
    } else {
        None
    };
    let column = resumed.unwrap_or_else(|| args["column"].as_u64().unwrap_or(1) as usize);
    if column > 1
        && window
            .first()
            .is_none_or(|line| column > line.chars().count())
    {
        return Err(CoreError::Refused("invalid_arguments"));
    }
    // A page this channel already read in this exact file state is not repeated: the
    // reply says so and the recorded coverage stands unchanged. `force_full` always
    // returns the content.
    let page_key = json!({"offset":start,"column":column,"limit":args["limit"].as_u64().unwrap_or(2000),
        "line_numbers":args["line_numbers"] != false});
    // The memory belongs to one stretch of the model's context: a new engine session or
    // attempt, or a compaction, may have dropped the content the model was shown, so a
    // page remembered in an earlier stretch is returned in full again.
    let context = context_epoch(store, i)?;
    if args["force_full"] != true && identity.is_none_or(|id| state["file_identity"] == json!(id)) {
        if let Some(prior) = state["last_pages"].as_array().and_then(|pages| {
            pages
                .iter()
                .find(|p| p["page"] == page_key && p["context"] == json!(context))
        }) {
            if i.role == "coordinator"
                && store.read(|db| {
                    let turn =
                        last_planning_turn(db, &i.task, &c.channel_id)?.map_or(0, |(id, _)| id);
                    Ok(state["planning_turn"].as_i64() != Some(turn))
                })?
            {
                // This reply confirms the same bytes in the new turn even
                // though its body was already delivered in the same context.
                save_verified_coverage(store, i, c, path, &state, binding, &verify)?;
            } else {
                verify()?;
            }
            let at = prior["at"].as_str().unwrap_or_default();
            let lines = prior["lines"].as_u64().unwrap_or(0);
            let complete = state["complete"] == true;
            meta["unchanged"] = json!(true);
            meta["unchanged_since"] = json!(at);
            meta["lines_returned"] = json!(lines);
            meta["total_lines"] = json!(total_lines);
            meta["start_line"] = json!(start);
            meta["start_column"] = json!(column);
            meta["end_line"] = prior["end_line"].clone();
            meta["next_offset"] = prior["next_offset"].clone();
            meta["next_column"] = prior["next_column"].clone();
            meta["read_coverage_complete"] = json!(complete);
            meta["full_content_sha256"] = if complete { json!(hash) } else { Value::Null };
            meta["message"] = json!(format!(
                "Unchanged since your read at {at}: the same {lines} lines of {path} with the same SHA-256. The content is not repeated and your read coverage is unchanged. Pass force_full true to receive the content again."));
            return Ok(crate::native_sources::reply(meta));
        }
    }
    let mut content = String::new();
    let mut truncated = Vec::new();
    let mut covered = state;
    let mut seen = covered["lines"].as_array().cloned().unwrap_or_default();
    // Characters of an over-long line already returned contiguously from its
    // start, by line number; the line joins `lines` once every one was returned.
    let mut segments = covered["partial_lines"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let prior_complete = covered["complete"] == true;
    // A batched page must fit the batch's inline item bound with its metadata, or the
    // batch defers it and it records no read coverage (review loops on
    // `review_file_coverage_required`); a direct page keeps the larger bound.
    let budget = page_budget(batched, path);
    let mut end = start - 1;
    let mut next_column = Value::Null;
    for (idx, line) in window
        .iter()
        .enumerate()
        .map(|(offset, line)| (start - 1 + offset, &**line))
    {
        let skip = if idx + 1 == start { column - 1 } else { 0 };
        let total = line.chars().count();
        // At most 2000 characters per segment; a final line break rides along.
        let body = total - usize::from(line.ends_with('\n'));
        let mut take = body.saturating_sub(skip).min(2000);
        if skip + take >= body {
            take = total - skip;
        }
        let mut segment = line.chars().skip(skip).take(take).collect::<String>();
        let number = if args["line_numbers"] == false {
            String::new()
        } else {
            format!("{}\t", idx + 1)
        };
        if serde_json::to_vec(&format!("{content}{number}{segment}"))?.len() > budget {
            if !content.is_empty() {
                break;
            }
            while segment.chars().count() > 1
                && serde_json::to_vec(&format!("{number}{segment}"))?.len() > budget
            {
                segment.pop();
            }
        }
        let reached = skip + segment.chars().count();
        content.push_str(&number);
        content.push_str(&segment);
        end = idx + 1;
        let key = (idx + 1).to_string();
        let prefix = segments.get(&key).and_then(Value::as_u64).unwrap_or(0) as usize;
        let prefix = if skip <= prefix {
            prefix.max(reached)
        } else {
            prefix
        };
        if prefix >= total {
            segments.remove(&key);
            if !seen.contains(&json!(idx + 1)) {
                seen.push(json!(idx + 1));
            }
        } else if prefix > 0 {
            segments.insert(key, json!(prefix));
        }
        if reached < total {
            // The rest of this line is the next page: continue it from `next_column`.
            truncated.push(idx + 1);
            next_column = json!(reached + 1);
            break;
        }
    }
    covered["lines"] = json!(seen);
    if segments.is_empty() {
        covered.as_object_mut().unwrap().remove("partial_lines");
    } else {
        covered["partial_lines"] = Value::Object(segments);
    }
    covered["complete"] = json!(prior_complete || seen.len() == total_lines);
    meta["content"] = json!(content);
    meta["total_lines"] = json!(total_lines);
    meta["start_line"] = json!(start);
    meta["start_column"] = json!(column);
    meta["end_line"] = json!(end);
    meta["complete"] =
        json!(start == 1 && column == 1 && end == total_lines && truncated.is_empty());
    meta["partial"] = json!(meta["complete"] != true);
    meta["next_offset"] = if !next_column.is_null() {
        json!(end)
    } else if end < total_lines {
        json!(end + 1)
    } else {
        Value::Null
    };
    meta["next_column"] = next_column;
    meta["truncated_lines"] = json!(truncated);
    meta["read_coverage_complete"] = covered["complete"].clone();
    meta["full_content_sha256"] = if covered["complete"] == true {
        json!(hash)
    } else {
        Value::Null
    };
    if !batched && start == 1 && column == 1 && i.role == "worker" {
        if let Some(assignment) = &i.assignment {
            let (waiters, proposals) = store.read(|db| {
                let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                if &current != i {
                    return Err(CoreError::Refused("channel_identity_changed"));
                }
                Ok((
                    policy::shared_file_waiters(db, &i.task, assignment, path)?,
                    policy::incoming_proposals(db, &i.task, assignment, &c.channel_id, path)?,
                ))
            })?;
            if !waiters.is_empty() {
                meta["shared_file_waiters"] = json!(waiters);
            }
            if !proposals.is_empty() {
                meta["shared_file_proposal_ids"] = json!(proposals);
            }
        }
    }
    // Use the same structured result and byte bound as batch delivery. A
    // retained output lookup does not record which project lines were read, so a
    // page the batch would defer records nothing and claims only the coverage
    // already recorded before it.
    verify()?;
    if !batched || serde_json::to_vec(&meta)?.len() <= crate::native_batch::ITEM_BYTES {
        if i.stage.as_deref() == Some("review") {
            covered.as_object_mut().unwrap().remove("next_read");
            if covered["complete"] != true && meta["next_offset"].is_number() {
                let mut next = json!({"path":path,"offset":meta["next_offset"]});
                if meta["next_column"].is_number() {
                    next["column"] = meta["next_column"].clone();
                }
                covered["next_read"] = next;
            }
        }
        if covered["complete"] == true && memory_source_path(path) {
            covered["fact_source_path"] = json!(path);
        }
        if let Some(identity) = identity {
            covered["file_identity"] = json!(identity);
        }
        let mut pages = covered["last_pages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        pages.retain(|p| p["page"] != page_key);
        pages.push(json!({"page":page_key,"context":context,"at":cortex_core::now(),"end_line":end,
            "lines":end.saturating_sub(start - 1),"next_offset":meta["next_offset"],"next_column":meta["next_column"]}));
        if pages.len() > 8 {
            pages.remove(0);
        }
        covered["last_pages"] = json!(pages);
        save_verified_coverage(store, i, c, path, &covered, binding, &verify)?;
    } else {
        meta["read_coverage_complete"] = json!(prior_complete);
        meta["full_content_sha256"] = if prior_complete {
            json!(hash)
        } else {
            Value::Null
        };
        meta["coverage_recorded"] = json!(false);
    }
    Ok(crate::native_sources::reply(meta))
}
/// Settle only a hash-bound intent. A legacy intent, changed/aliased path or
/// missing observation remains unknown. No effect is replayed, including when
/// the old bytes remain: that is a terminal unchanged acknowledgement.
fn reconcile_file(
    store: &Store,
    task: &str,
    actor: &str,
    key: &str,
    intent: &Value,
) -> CoreResult<Option<Value>> {
    let Some(path) = intent["path"].as_str() else {
        return Ok(None);
    };
    let (Some(before), Some(after)) = (
        intent["before_sha256"].as_str(),
        intent["after_sha256"].as_str(),
    ) else {
        return Ok(None);
    };
    if after.len() != 64 || intent["reply"]["structuredContent"]["sha256"] != after {
        return Ok(None);
    }
    let workspace = intent["workspace"].as_str().map(Path::new);
    if let Some(binding) = intent.get("checkout") {
        if binding["root"].as_str().map(Path::new) != workspace
            || !retained_checkout_matches(store, task, binding)?
        {
            return Ok(None);
        }
    } else if store.read(|db| Ok(task_root(db, task)? != store.key().checkout_root()))? {
        // A legacy partial receipt cannot establish a worktree effect.
        return Ok(None);
    }
    if let Some(workspace) = workspace.filter(|_| intent.get("checkout").is_none()) {
        let current = store.read(|db| task_root(db, task))?;
        if workspace != current {
            return Ok(None);
        }
    }
    let observed = match parent(
        workspace.unwrap_or_else(|| store.key().checkout_root()),
        path,
    ) {
        Ok((folder, name)) => match bytes(&folder, &name) {
            Ok(b) => b.map(|(b, _)| digest(&b)).unwrap_or("absent".into()),
            Err(_) => return Ok(None),
        },
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => "absent".into(),
        Err(_) => return Ok(None),
    };
    let mut settled = intent.clone();
    if observed == after {
        settled["reconciliation"] = json!("after_hash_matches");
    } else if observed == before {
        settled["reply"] = json!({"isError":true,"content":[{"type":"text","text":"file_effect_not_applied"}],
            "structuredContent":{"path":path,"outcome":"unchanged","sha256":observed,"replayed":false}});
        settled["reconciliation"] = json!("before_hash_matches");
    } else {
        return Ok(None);
    }
    settled["complete"] = json!(true);
    settled["replayed"] = json!(false);
    store.write(|db| {
        let count = db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=? AND result_json=?",
            (settled.to_string(), task, actor, key, intent.to_string()))?;
        if count != 1 { return Err(CoreError::Refused("file_intent_changed")); }
        lifecycle::event_tx(db, task, "NATIVE_PROJECT_RECONCILED",
            json!({"channel_id":actor,"request_key":key,"path":path,"sha256":observed,
                "reconciliation":settled["reconciliation"],"replayed":false}))?;
        Ok(())
    })?;
    Ok(Some(settled))
}
#[cfg(test)]
mod effective_scope_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};

    #[test]
    fn scope_matching_never_uses_a_symmetric_overlap_as_a_grant() {
        for (scope, path, allowed) in [
            (".", "src/lib.rs", true),
            ("**/*", "src", true),
            ("src", "src/lib.rs", true),
            ("src/lib.rs", "src", false),
            ("src", "src2/lib.rs", false),
            ("src/**", "src", true),
            ("src/**", "src/deep/lib.rs", true),
            ("src/**/test?.rs", "src/deep/test1.rs", true),
            ("src/*.rs", "src/deep/lib.rs", false),
            ("src/*.rs", "src/lib.rs", true),
            ("routes/[slug]", "routes/[slug]/page.rs", true),
            ("routes/[slug]", "routes/s/page.rs", false),
            ("../src", "src/lib.rs", false),
        ] {
            assert_eq!(scope_covers(scope, path), allowed, "{scope:?} {path:?}");
        }
    }

    #[test]
    fn grants_require_a_live_current_assignment_and_do_not_override_denials() {
        let root = std::env::temp_dir().join(format!(
            "project-authority-{}",
            crate::native_effects::identity().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "Scoped work", "owner")
            .unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src/**\"]','execution','running','a',NULL)", [])?;
            let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &c, "engine")?;
            Ok(c)
        }).unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let check_with_scope = |path: &str, scoped: bool| {
            store
                .write(|db| {
                    authorize(db, &i, &c, None)?;
                    writable_target(db, &i, &root, path, scoped)
                })
                .err()
                .map(|e| e.code())
        };
        let check = |path: &str| check_with_scope(path, true);
        assert_eq!(check_with_scope("other/a.rs", false), None);
        assert_eq!(check("src/a.rs"), None);
        assert_eq!(check("other/a.rs"), Some("write_outside_assignment_scope"));
        store
            .write(|db| {
                policy::request_access_tx(db, "t", &c.channel_id, "expand", &["other".into()])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(check("other/a.rs"), None);
        assert_eq!(
            check(".cortex-dev/cortex.sqlite3"),
            Some("private_or_invalid_path")
        );
        // A scoped live-store write is still refused if a caller admits the
        // private name before reaching the final effect check.
        {
            let _admission = Admitted::enter(".cortex-dev/cortex.sqlite3");
            assert_eq!(
                check(".cortex-dev/cortex.sqlite3"),
                Some("cortex_live_store")
            );
        }
        assert_ne!(check("AGENTS.md"), Some("rule_file_protected"));
        store.write(|db| {
            lifecycle::event_tx(db, "t", "USER_STEERING",
                json!({"text":"deny-write: other","deny_write":["other"],"request":"owner-denial"}))?;
            Ok(())
        }).unwrap();
        assert_eq!(check("other/a.rs"), Some("write_denied"));
        assert_eq!(check_with_scope("other/a.rs", false), Some("write_denied"));
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json=? WHERE task_id='t' AND assignment_ref='a'",
                [json!(["src/a.rs", "src/b.rs"]).to_string()])?;
            lifecycle::event_tx(db, "t", "SHARED_FILE_PROPOSAL_SCOPE", json!({
                "revision":1,"assignment_ref":"a","node":"n",
                "files":[{"path":"src/a.rs","holder_assignment":"writer"}],
            }))?;
            assert_eq!(policy::request_access_tx(db, "t", &c.channel_id, "take-shared", &["src/a.rs".into()])
                .unwrap_err().code(), "shared_file_proposal_only");
            // A directory that merely contains the shared file is not a write target of it.
            assert_ne!(
                policy::request_access_tx(db, "t", &c.channel_id, "take-dir", &["src".into()])
                    .err().map(|e| e.code().to_owned()).as_deref(),
                Some("shared_file_proposal_only")
            );
            Ok(())
        }).unwrap();
        assert_eq!(check("src/a.rs"), Some("shared_file_proposal_only"));
        assert_eq!(
            check_with_scope("src/a.rs", false),
            Some("shared_file_proposal_only")
        );
        assert_eq!(check("src/b.rs"), None);
        // A host command names no write target (its working directory is not one):
        // admitted while the shared file is proposal-only.
        assert!(store.write(|db| writable(db, &i, None)).is_ok());
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET revision=2", [])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(check("src/a.rs"), Some("channel_authority_refused"));
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod precondition_tests {
    use super::*;

    #[test]
    fn read_preconditions_match_the_oracle_priority_and_do_not_grant_authority() {
        let partial = json!({"sha256":"old","complete":false});
        let complete = json!({"sha256":"old","complete":true});
        for (state, hash, whole, expected) in [
            (None, "new", false, "gateway_read_required"),
            (None, "new", true, "gateway_complete_read_required"),
            (
                Some(&partial),
                "old",
                true,
                "gateway_complete_read_required",
            ),
            (
                Some(&partial),
                "new",
                true,
                "gateway_complete_read_required",
            ),
            (Some(&partial), "new", false, "gateway_stale_read"),
            (Some(&complete), "new", true, "gateway_stale_read"),
        ] {
            let error = require_read(state, hash, whole).unwrap_err();
            assert_eq!(error.code(), expected);
            let reply = file_error(error.code());
            assert_eq!(reply["structuredContent"]["write_state"], "rejected");
            assert!(reply["structuredContent"]["correction"]
                .as_str()
                .unwrap()
                .contains("not an access refusal"));
        }
        require_read(Some(&partial), "old", false).unwrap();
        require_read(Some(&complete), "old", true).unwrap();
        // Actual authority decisions must never acquire read-recovery guidance.
        for code in [
            "write_denied",
            "private_or_invalid_path",
            "writing_worker_required",
            "file_outcome_unknown",
        ] {
            assert!(file_error(code).get("structuredContent").is_none());
        }
    }
}
#[cfg(test)]
mod long_line_tests {
    mod question_scope;
    use super::*;
    use cortex_core::{
        lifecycle::{completion, TaskMachine},
        OpenMode, ProjectKey, StoreChannel,
    };
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    /// A running review-stage reviewer channel on a fresh project store.
    fn reviewer() -> (Fixture, Store, Identity, Credential) {
        let root = std::env::temp_dir().join(format!(
            "long-lines-{}",
            crate::native_effects::identity().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let f = Fixture(root);
        let store = Store::open(
            ProjectKey::new(&f.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "review", "owner")
            .unwrap();
        let c = store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','running','ar',NULL)", [])?;
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "ar" })?;
                channels::bind_session_tx(db, &c, "engine")?;
                Ok(c)
            })
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        (f, store, i, c)
    }
    fn page(store: &Store, i: &Identity, c: &Credential, args: Value) -> Value {
        read(store, i, c, &args, false).unwrap()["structuredContent"].take()
    }

    fn scans() -> u64 {
        stream::SCANS.with(|n| n.get())
    }
    fn window_bytes() -> u64 {
        stream::WINDOW_BYTES.with(|n| n.get())
    }

    /// A page of a large file is read from the file without the lines before it being
    /// held and without the lines after it being read; the whole-file hash is computed
    /// once per exact file state and a changed file is hashed again.
    #[test]
    fn a_page_of_a_large_file_is_streamed_and_its_hash_cached_per_file_state() {
        stream::set_racy_window_ns(0);
        let (f, store, i, c) = reviewer();
        let text: String = (1..=120_000)
            .map(|n| format!("row {n:>7} {}\n", "x".repeat(20)))
            .collect();
        assert!(text.len() > 3_000_000);
        fs::write(f.0.join("big.txt"), &text).unwrap();
        let (before_scans, before_bytes) = (scans(), window_bytes());
        let first = page(
            &store,
            &i,
            &c,
            json!({"path":"big.txt","offset":5,"limit":3}),
        );
        assert_eq!(scans(), before_scans + 1, "cold: one streaming pass");
        assert_eq!(first["sha256"], digest(text.as_bytes()));
        assert_eq!(first["total_lines"], 120_000);
        assert_eq!(first["end_line"], 7);
        assert!(first["content"]
            .as_str()
            .unwrap()
            .starts_with("5\trow       5"));
        // The page is the only part taken from the file for the window.
        assert!(window_bytes() - before_bytes < 1024);
        // Another page of the same file state: cache warm, no scan, reads near its page only.
        let mid = window_bytes();
        let tail = page(
            &store,
            &i,
            &c,
            json!({"path":"big.txt","offset":119_999,"limit":10}),
        );
        assert_eq!(scans(), before_scans + 1, "warm: no second pass");
        assert_eq!(tail["end_line"], 120_000);
        assert!(tail["next_offset"].is_null());
        assert!(window_bytes() - mid <= text.len() as u64);
        assert_eq!(
            current_sha256(&f.0, "big.txt"),
            Some(digest(text.as_bytes()))
        );
        assert_eq!(
            scans(),
            before_scans + 1,
            "write-precondition hash is served from the cache"
        );
        // The same size with other bytes is a different file state: hashed again.
        std::thread::sleep(std::time::Duration::from_millis(30));
        let changed = text.replacen("row       5", "row       6", 1);
        assert_eq!(changed.len(), text.len());
        fs::write(f.0.join("big.txt"), &changed).unwrap();
        let after = page(
            &store,
            &i,
            &c,
            json!({"path":"big.txt","offset":5,"limit":3}),
        );
        assert_eq!(scans(), before_scans + 2, "changed state: scanned again");
        assert_eq!(after["sha256"], digest(changed.as_bytes()));
        assert_ne!(after["sha256"], first["sha256"]);
        assert_eq!(
            current_sha256(&f.0, "big.txt"),
            Some(digest(changed.as_bytes()))
        );
    }

    /// A file whose newest timestamp is within the racy window is never cached: a second
    /// write in the same timestamp tick could keep the identity.
    #[test]
    fn a_recently_modified_file_state_is_not_cached() {
        stream::set_racy_window_ns(2_000_000_000);
        let (f, store, i, c) = reviewer();
        fs::write(f.0.join("fresh.txt"), "a\nb\n").unwrap();
        let before = scans();
        for _ in 0..2 {
            page(
                &store,
                &i,
                &c,
                json!({"path":"fresh.txt","force_full":true}),
            );
        }
        assert_eq!(scans(), before + 2);
        stream::set_racy_window_ns(0);
    }

    #[test]
    fn a_non_text_large_file_streams_to_a_hash_bound_binary_reply() {
        stream::set_racy_window_ns(0);
        let (f, store, i, c) = reviewer();
        let mut body = b"head".repeat(100_000);
        body.extend_from_slice(&[0xff, 0x00, 0xfe]);
        fs::write(f.0.join("data.bin"), &body).unwrap();
        let reply = page(&store, &i, &c, json!({"path":"data.bin"}));
        assert_eq!(reply["binary"], true);
        assert_eq!(reply["sha256"], digest(&body));
        assert_eq!(
            read_state(&store, &i, &c, "data.bin", None)
                .unwrap()
                .unwrap()["content"],
            "binary"
        );
        // A multi-byte character split by the read chunk boundary is still text.
        let wide = format!("{}é\n{}\n", "a".repeat(64 * 1024 - 1), "é".repeat(40_000));
        fs::write(f.0.join("wide.txt"), &wide).unwrap();
        let reply = page(&store, &i, &c, json!({"path":"wide.txt","limit":1}));
        assert!(reply["binary"].is_null(), "{reply}");
        assert_eq!(reply["total_lines"], 2);
        assert_eq!(reply["sha256"], digest(wide.as_bytes()));
    }

    /// A page read again in an unchanged file is answered without its content; the
    /// coverage the first read recorded stands, and `force_full` returns the content.
    #[test]
    fn an_unchanged_repeat_read_is_short_and_keeps_its_coverage() {
        stream::set_racy_window_ns(0);
        let (f, store, i, c) = reviewer();
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        fs::write(f.0.join("a.txt"), &text).unwrap();
        let args = json!({"path":"a.txt","limit":10});
        let first = page(&store, &i, &c, args.clone());
        assert!(first["content"].as_str().unwrap().contains("line 10"));
        assert!(first["unchanged"].is_null());
        let covered = read_state(&store, &i, &c, "a.txt", None).unwrap().unwrap();
        let again = page(&store, &i, &c, args.clone());
        assert_eq!(again["unchanged"], true);
        assert!(again["content"].is_null());
        assert_eq!(again["lines_returned"], 10);
        assert_eq!(again["start_column"], 1);
        assert_eq!(again["end_line"], 10);
        assert_eq!(again["next_offset"], 11);
        assert_eq!(again["total_lines"], 30);
        assert!(again["unchanged_since"].as_str().is_some());
        assert_eq!(again["sha256"], first["sha256"]);
        assert_eq!(
            read_state(&store, &i, &c, "a.txt", None).unwrap().unwrap(),
            covered,
            "an unchanged reply records nothing new"
        );
        // Another page is new content; the explicit flag returns the content again.
        let next = page(
            &store,
            &i,
            &c,
            json!({"path":"a.txt","offset":11,"limit":10}),
        );
        assert!(next["content"].as_str().unwrap().contains("line 11"));
        let forced = page(
            &store,
            &i,
            &c,
            json!({"path":"a.txt","limit":10,"force_full":true}),
        );
        assert_eq!(forced["content"], first["content"]);
        // Coverage still accumulates and completes across the repeated and new pages.
        page(
            &store,
            &i,
            &c,
            json!({"path":"a.txt","offset":21,"limit":10}),
        );
        assert_eq!(
            read_state(&store, &i, &c, "a.txt", None).unwrap().unwrap()["complete"],
            true
        );
        // A changed file is read in full again.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(f.0.join("a.txt"), text.replace("line 3\n", "line X\n")).unwrap();
        let changed = page(&store, &i, &c, args);
        assert!(changed["unchanged"].is_null());
        assert!(changed["content"].as_str().unwrap().contains("line X"));
        // The repeat holds in a batch too.
        let batched = read(&store, &i, &c, &json!({"path":"a.txt","limit":10}), true).unwrap();
        assert_eq!(batched["structuredContent"]["unchanged"], true);
    }

    /// A model whose context was compacted, or whose work continues in a new engine
    /// session, never receives `unchanged` for content it may have lost.
    #[test]
    fn a_compaction_or_a_new_session_resets_the_repeat_read_memory() {
        stream::set_racy_window_ns(0);
        let (f, store, i, c) = reviewer();
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        fs::write(f.0.join("a.txt"), &text).unwrap();
        let args = json!({"path":"a.txt","limit":10});
        page(&store, &i, &c, args.clone());
        assert_eq!(page(&store, &i, &c, args.clone())["unchanged"], true);
        store
            .write(|db| {
                cortex_core::recovery_context::generation_tx(
                    db,
                    &c,
                    "observed_compaction",
                    Some("compact-1"),
                )?;
                Ok(())
            })
            .unwrap();
        let after = page(&store, &i, &c, args.clone());
        assert!(after["unchanged"].is_null());
        assert!(after["content"].as_str().unwrap().contains("line 10"));
        assert_eq!(page(&store, &i, &c, args.clone())["unchanged"], true);
        store
            .write(|db| {
                db.execute(
                    "UPDATE delegation_provisioning SET engine_session_ref='engine-after-resume' WHERE channel_id=?",
                    [&c.channel_id],
                )?;
                Ok(())
            })
            .unwrap();
        let resumed = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let fresh = page(&store, &resumed, &c, args.clone());
        assert!(fresh["unchanged"].is_null());
        assert!(fresh["content"].as_str().unwrap().contains("line 10"));
        assert_eq!(page(&store, &resumed, &c, args)["unchanged"], true);
    }

    /// Read receipts are committed without an fsync wait but are visible to every
    /// decision at once, from another connection included.
    #[test]
    fn read_coverage_is_committed_visibly_and_flushed_by_the_next_durable_commit() {
        let (f, store, i, c) = reviewer();
        fs::write(f.0.join("a.txt"), "one\ntwo\n").unwrap();
        page(&store, &i, &c, json!({"path":"a.txt"}));
        let visible = |store: &Store| {
            store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM runtime_requests WHERE operation='native_file_read' AND task_id='t'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?)
                })
                .unwrap()
        };
        assert_eq!(visible(&store), 1);
        // The connection is back at the durable level, so the next ordinary write
        // (a result submission, a verdict) commits with FULL and flushes the receipt.
        let level: i64 = store
            .read(|db| Ok(db.query_row("PRAGMA synchronous", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(level, 2);
        store
            .write(|db| {
                Ok(db
                    .execute("UPDATE runtime_tasks SET revision=revision", [])
                    .map(|_| ())?)
            })
            .unwrap();
        assert_eq!(visible(&store), 1);
    }

    #[test]
    fn review_env_example_is_ordinary_text_only_for_the_exact_template() {
        let (f, store, i, c) = reviewer();
        fs::create_dir(f.0.join("app")).unwrap();
        let template = "HOST=localhost\nPORT=8080\n";
        let sha = digest(template.as_bytes());
        for (path, batched) in [(".env.example", false), ("app/.env.example", true)] {
            fs::write(f.0.join(path), template).unwrap();
            assert_eq!(protected(&f.0, path), Some(Protected::Credential));
            assert!(!review_protected(&f.0, path));
            let mut packet = json!({"changed_files":{"required":1,"files":[{
                "path":path,"required":true,"change":"added","current_sha256":sha,
                "review_content":"sensitive_properties"
            }]}});
            assert_eq!(
                add_review_lines(&f.0, None, &mut packet),
                Some(template.len())
            );
            assert!(packet["changed_files"]["files"][0]["review_content"].is_null());
            assert_eq!(
                read(
                    &store,
                    &i,
                    &c,
                    &json!({"path":path,"metadata_only":true}),
                    batched
                )
                .unwrap_err()
                .code(),
                "metadata_only_requires_credential_file"
            );
            save_read_coverage(
                &store,
                &i,
                &c,
                path,
                &json!({"sha256":sha,"complete":true,"metadata_only":true}),
                None,
            )
            .unwrap();
            let first = read(&store, &i, &c, &json!({"path":path,"limit":1}), batched).unwrap();
            assert!(first["structuredContent"]["content"]
                .as_str()
                .unwrap()
                .contains("HOST=localhost"));
            assert_eq!(first["structuredContent"]["read_coverage_complete"], false);
            read(&store, &i, &c, &json!({"path":path,"offset":2}), batched).unwrap();
            let receipt = read_state(&store, &i, &c, path, None).unwrap().unwrap();
            assert_eq!(receipt["sha256"], sha);
            assert_eq!(receipt["complete"], true);
            assert!(!completion::property_only_receipt(&receipt));
        }
        for path in [
            ".env",
            ".ENV.EXAMPLE",
            "app/.env.example.local",
            ".env.example.bak",
            "app/.env.local",
            ".env/.env.example",
            "app/credentials.json",
        ] {
            assert!(review_protected(&f.0, path));
            assert_eq!(
                read(&store, &i, &c, &json!({"path":path}), true)
                    .unwrap_err()
                    .code(),
                "credential_review_metadata_required"
            );
        }
        fs::write(f.0.join(".env"), "PORT=1234").unwrap();
        let alias = f.0.join("app/.env.example");
        fs::remove_file(&alias).unwrap();
        fs::hard_link(f.0.join(".env"), &alias).unwrap();
        assert!(read(&store, &i, &c, &json!({"path":"app/.env.example"}), false).is_err());
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("../.env", &alias).unwrap();
        assert!(read(&store, &i, &c, &json!({"path":"app/.env.example"}), true).is_err());
    }

    #[test]
    fn metadata_only_credential_read_is_redacted_and_size_bound() {
        let (f, store, i, c) = reviewer();
        fs::write(
            f.0.join(".env"),
            "API_KEY=super-secret\nSAFE_FLAG=1\n# ignored\nBAD-NAME=hidden\n",
        )
        .unwrap();
        let result = read(
            &store,
            &i,
            &c,
            &json!({"path":".env","metadata_only":true,
                "property_names":["API_KEY","SAFE_FLAG","missing"]}),
            false,
        )
        .unwrap()["structuredContent"]
            .clone();
        let rendered = result.to_string();
        assert!(!rendered.contains("super-secret"));
        assert!(!rendered.contains("hidden"));
        assert_eq!(result["values_exposed"], false);
        assert_eq!(result["properties"][0]["name"], "API_KEY");
        assert_eq!(result["properties"][0]["present"], true);
        assert_eq!(result["properties"][2]["present"], false);
        assert_eq!(result["property_check_complete"], true);
        let receipt = read_state(&store, &i, &c, ".env", None).unwrap().unwrap();
        assert_eq!(receipt["content"], "sensitive_properties");
        assert_eq!(receipt["values_exposed"], false);
        assert!(!receipt.to_string().contains("super-secret"));
        for batched in [false, true] {
            assert_eq!(
                read(&store, &i, &c, &json!({"path":".env"}), batched)
                    .unwrap_err()
                    .code(),
                "credential_review_metadata_required"
            );
        }
        let empty = read(
            &store,
            &i,
            &c,
            &json!({"path":".env","metadata_only":true}),
            false,
        )
        .unwrap()["structuredContent"]
            .clone();
        assert_eq!(empty["properties"].as_array().unwrap().len(), 0);
        assert_eq!(empty["property_check_complete"], false);
        fs::write(f.0.join(".env.binary"), [0xff, 0x00, 0xfe]).unwrap();
        let binary = read(
            &store,
            &i,
            &c,
            &json!({"path":".env.binary","metadata_only":true}),
            false,
        )
        .unwrap()["structuredContent"]
            .clone();
        assert_eq!(binary["file_kind"], "binary");
        assert_eq!(binary["property_check_complete"], false);
        assert!(!binary.to_string().contains("255"));
        assert!(
            read(
                &store,
                &i,
                &c,
                &json!({"path":".env","metadata_only":true,"property_names":["BAD-NAME"]}),
                false,
            )
            .unwrap_err()
            .code()
                == "invalid_arguments"
        );

        fs::write(
            f.0.join(".env.multiline"),
            "BLOB=\"first line\nAPI_KEY=interior-secret\nlast line\"\n",
        )
        .unwrap();
        let multiline = read(
            &store,
            &i,
            &c,
            &json!({"path":".env.multiline","metadata_only":true,
                "property_names":["BLOB","API_KEY"]}),
            false,
        )
        .unwrap()["structuredContent"]
            .clone();
        assert_eq!(multiline["properties"][0]["present"], true);
        assert_eq!(multiline["properties"][1]["present"], false);
        assert!(multiline["limitations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "multiline_values_not_verified"));

        fs::write(f.0.join(".env.large"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert_eq!(
            read(
                &store,
                &i,
                &c,
                &json!({"path":".env.large","metadata_only":true}),
                false
            )
            .unwrap_err()
            .code(),
            "file_missing_or_too_large"
        );
        std::os::unix::fs::symlink(".env", f.0.join(".env.link")).unwrap();
        assert_eq!(
            read(
                &store,
                &i,
                &c,
                &json!({"path":".env.link","metadata_only":true}),
                false
            )
            .unwrap_err()
            .code(),
            "symlink_refused"
        );
        assert_eq!(
            read(
                &store,
                &i,
                &c,
                &json!({"path":"README.md","metadata_only":true}),
                false
            )
            .unwrap_err()
            .code(),
            "metadata_only_requires_credential_file"
        );
    }
    #[test]
    fn staged_project_reads_bind_receipts_to_delivered_files_and_refuse_drift() {
        let (f, store, i, c) = reviewer();
        for path in ["a.txt", "b.txt", "c.txt"] {
            fs::write(f.0.join(path), format!("{path}\n")).unwrap();
        }
        let [a, b, changed] = std::thread::scope(|scope| {
            let root = &f.0;
            let folder = open_project_root(root).unwrap();
            ["a.txt", "b.txt", "c.txt"]
                .map(|path| {
                    let folder = folder.try_clone().unwrap();
                    scope
                        .spawn(move || PreparedRead::capture(root, &folder, path).unwrap().unwrap())
                })
                .map(|io| io.join().unwrap())
        });
        // Even a same-length replacement with the same text has new file identity.
        fs::write(f.0.join("replacement"), "c.txt\n").unwrap();
        fs::rename(f.0.join("replacement"), f.0.join("c.txt")).unwrap();
        for (path, file) in [("a.txt", a), ("b.txt", b)] {
            assert!(read_state(&store, &i, &c, path, None).unwrap().is_none());
            let args = json!({"path":path,"line_numbers":false});
            let reply = file
                .deliver(&store, &i, &c, &args, true, &f.0, None)
                .unwrap();
            let body = &reply["structuredContent"];
            let receipt = read_state(&store, &i, &c, path, None).unwrap().unwrap();
            assert_eq!(body["content"], format!("{path}\n"));
            assert_eq!(body["sha256"], receipt["sha256"]);
            assert_eq!(receipt["complete"], true);
        }
        assert_eq!(
            changed
                .deliver(&store, &i, &c, &json!({"path":"c.txt"}), true, &f.0, None)
                .unwrap_err()
                .code(),
            "project_unobservable_changed_while_reading"
        );
        assert!(read_state(&store, &i, &c, "c.txt", None).unwrap().is_none());
    }

    #[test]
    fn scoped_project_reads_commit_in_order_while_another_task_stream_is_locked() {
        use cortex_core::store::executor::{LiveTarget, StoreExecutor};
        use std::{os::unix::fs::OpenOptionsExt, sync::mpsc, time::Duration};
        let (f, store, identity, credential) = reviewer();
        let report = cortex_core::pipeline::sync(&store, "t", None)
            .unwrap()
            .unwrap();
        let key = store.key().clone();
        drop(store);
        let executor = StoreExecutor::open_workspace(key.clone()).unwrap();
        executor
            .write(|tx| {
                tx.execute("INSERT INTO tasks VALUES ('busy','/fixture','now')", [])?;
                tx.execute(
                    "INSERT INTO acp_host_sessions VALUES ('busy','/fixture','busy','{}','{}','[]','now',NULL)",
                    [],
                )?;
                Ok(())
            })
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
        let dir = key.directory().join("history-jsonl");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let lock = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{}.jsonl", digest(b"agent_message\0busy"))))
            .unwrap();
        lock.lock().unwrap();
        let (send, entered) = mpsc::channel();
        executor
            .write_live(
                "busy",
                "busy-message".into(),
                move || {
                    send.send(()).unwrap();
                    "busy".into()
                },
                |_| {
                    Ok(vec![LiveTarget {
                        session: "busy".into(),
                        seq: 0,
                        message_id: "busy-message".into(),
                    }])
                },
                |_| panic!("unexpected live fallback"),
            )
            .unwrap();
        let limit = Duration::from_secs(5);
        entered.recv_timeout(limit).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let path = "input.txt";
        fs::write(f.0.join(path), "first\nsecond\n").unwrap();
        let (display, ordered) = mpsc::channel();
        executor
            .write_display("t", move |_| {
                display.send(()).unwrap();
                Ok(())
            })
            .unwrap();
        for (offset, batched, expected) in [(1, false, "first\n"), (2, true, "second\n")] {
            let folder = open_project_root(&f.0).unwrap();
            let observed = ProjectRead {
                authority: identity.clone(),
                root: f.0.clone(),
                path: path.into(),
                binding: None,
                file: Ok(PreparedRead::capture(&f.0, &folder, path).unwrap().unwrap()),
            };
            let args = json!({"path":path, "offset":offset, "limit":1, "line_numbers":false});
            let reply = executor
                .tool_read(credential.clone(), move |store, c, i| {
                    observed.deliver(store, i, c, &args, batched)?
                })
                .unwrap();
            let result = runtime
                .block_on(async { tokio::time::timeout(limit, reply).await })
                .expect("project read stalled behind unrelated history")
                .unwrap()
                .unwrap();
            assert_eq!(result["structuredContent"]["content"], expected);
            if offset == 1 {
                ordered
                    .try_recv()
                    .expect("task-local display was overtaken");
            }
        }
        let page = executor
            .tool_read(credential.clone(), move |store, c, i| {
                let (_, receipt) = crate::native_documents::read_tool(
                    store,
                    c,
                    i,
                    "read_report",
                    &json!({"report_id": report}),
                )?;
                Ok(receipt.unwrap())
            })
            .unwrap();
        let page = runtime
            .block_on(async { tokio::time::timeout(limit, page).await })
            .expect("report page stalled")
            .unwrap()
            .unwrap();
        assert!(!page.required());
        // Optional reports queue the receipt without waiting. The next
        // task-local operation must observe it even while the peer is held.
        let recorded_page = executor
            .write_channel_receipt(credential.clone(), move |db, c, i| page.record(db, c, i))
            .unwrap();
        let skill = crate::native_skill_receipts::body_metadata(
            &json!({"skill":"fixture","body":"read fixture"}),
        )
        .unwrap();
        for _ in 0..2 {
            let copy = skill.clone();
            let recorded = executor
                .write_channel_receipt(credential.clone(), move |db, c, i| {
                    let pages = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='REPORT_PAGE_READ'
                     AND json_extract(payload_json,'$.channel_id')=?",
                    (&i.task, &c.channel_id), |row| row.get::<_, i64>(0),
                )?;
                    assert_eq!(pages, 1);
                    crate::native_skill_receipts::record(
                        db,
                        c,
                        i,
                        vec![crate::native_skill_receipts::Delivery::Inline(copy)],
                    )
                })
                .unwrap();
            runtime
                .block_on(async { tokio::time::timeout(limit, recorded).await })
                .expect("skill receipt stalled")
                .unwrap()
                .unwrap();
        }
        recorded_page.blocking_recv().unwrap().unwrap();
        for skill in [false, true] {
            let bytes = serde_json::to_vec(&json!({"body":"a".repeat(34_000)})).unwrap();
            let original = bytes.clone();
            let output = executor
                .tool_read(credential.clone(), move |store, c, i| {
                    crate::native_commands::retain_tool_json(store, i, c, &bytes, skill)
                })
                .unwrap();
            let output = runtime
                .block_on(async { tokio::time::timeout(limit, output).await })
                .expect("tool output storage stalled")
                .unwrap()
                .unwrap();
            let readback = executor
                .tool_read(credential.clone(), move |store, c, i| {
                    let args = json!({"large_output_id":output["large_output_id"]});
                    execute_bound(
                        store,
                        i,
                        c,
                        "read_large_output",
                        &args,
                        false,
                        store.key().checkout_root(),
                        false,
                        None,
                    )
                })
                .unwrap();
            let readback = runtime
                .block_on(async { tokio::time::timeout(limit, readback).await })
                .expect("tool output readback stalled")
                .unwrap()
                .unwrap();
            assert_eq!(readback["structuredContent"]["integrity_verified"], true);
            assert_eq!(
                readback["structuredContent"]["output"]
                    .as_str()
                    .unwrap()
                    .as_bytes(),
                original
            );
        }
        let progress = executor.tool_read(credential.clone(), move |store, c, i| {
            let skills = store.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='NATIVE_SKILL_DELIVERED'
                 AND json_extract(payload_json,'$.channel_id')=?",
                (&i.task, &c.channel_id), |row| row.get::<_, i64>(0),
            )?))?;
            assert_eq!(skills, 1);
            Ok(read_state(store, i, c, path, None)?.unwrap()["complete"].clone())
        }).unwrap();
        assert_eq!(
            runtime
                .block_on(async { tokio::time::timeout(limit, progress).await })
                .expect("read progress stalled")
                .unwrap()
                .unwrap(),
            true
        );
        let (display, ordered) = mpsc::channel();
        executor
            .write_display("t", move |_| {
                display.send(()).unwrap();
                Ok(())
            })
            .unwrap();
        let receipt = executor
            .write_channel_receipt(credential.clone(), move |db, _, i| {
                ordered
                    .try_recv()
                    .expect("permission receipt overtook this task's display");
                assert_eq!(i.session.as_deref(), Some("engine"));
                cortex_core::permission_decisions::receipt_tx(
                    db,
                    &i.task,
                    &i.attempt,
                    "permission-request",
                    "Read file",
                    "reject_once",
                )
            })
            .unwrap();
        runtime
            .block_on(async { tokio::time::timeout(limit, receipt).await })
            .expect("permission receipt stalled behind unrelated history")
            .unwrap()
            .unwrap();
        let recorded = executor
            .tool_read(credential.clone(), |store, _, identity| {
                store.permission_receipt_outcome(
                    &identity.task,
                    &identity.attempt,
                    "permission-request",
                )
            })
            .unwrap();
        assert_eq!(
            runtime
                .block_on(async { tokio::time::timeout(limit, recorded).await })
                .expect("permission receipt readback stalled")
                .unwrap()
                .unwrap()
                .as_deref(),
            Some("reject_once")
        );
        drop(lock);
        let channel = credential.channel_id.clone();
        let revoke = executor
            .write(move |tx| channels::revoke_tx(tx, &channel))
            .unwrap();
        let stale_receipt = executor
            .write_channel_receipt(credential.clone(), |_, _, _| -> CoreResult<()> {
                panic!("revoked channel reached permission receipt")
            })
            .unwrap();
        let stale = executor
            .tool_read(credential, |_, _, _| -> CoreResult<()> {
                panic!("revoked channel reached receipt readback")
            })
            .unwrap();
        revoke.blocking_recv().unwrap().unwrap();
        assert!(stale_receipt.blocking_recv().unwrap().is_err());
        assert!(stale.blocking_recv().unwrap().is_err());
    }

    #[test]
    fn scoped_tool_output_drops_unpublished_body_after_revocation() {
        let (_f, store, identity, credential) = reviewer();
        store
            .write(|db| channels::revoke_tx(db, &credential.channel_id))
            .unwrap();
        let dir = store
            .key()
            .directory()
            .join(&identity.task)
            .join(".native-output");
        let before = fs::read_dir(&dir).map_or(0, Iterator::count);
        let error = crate::native_commands::retain_tool_json(
            &store,
            &identity,
            &credential,
            b"expired reply",
            false,
        )
        .unwrap_err();
        assert_eq!(
            error.code(),
            store
                .read(|db| channels::authenticate(
                    db,
                    &credential.channel_id,
                    credential.secret(),
                    true
                ))
                .unwrap_err()
                .code()
        );
        assert_eq!(fs::read_dir(dir).unwrap().count(), before);
        assert_eq!(
            store
                .read(|db| Ok(db.query_row(
                    "SELECT count(*) FROM large_outputs WHERE task_id=?",
                    [&identity.task],
                    |r| r.get::<_, i64>(0),
                )?))
                .unwrap(),
            0
        );
    }

    #[test]
    fn staged_project_read_cannot_grant_coverage_after_revocation() {
        let (f, store, i, c) = reviewer();
        let path = "input.txt";
        fs::write(f.0.join(path), "reviewable text\n").unwrap();
        let folder = open_project_root(&f.0).unwrap();
        let file = PreparedRead::capture(&f.0, &folder, path).unwrap().unwrap();
        store
            .write(|db| channels::revoke_tx(db, &c.channel_id))
            .unwrap();
        assert!(file
            .deliver(&store, &i, &c, &json!({"path":path}), false, &f.0, None)
            .is_err());
        assert!(read_state(&store, &i, &c, path, None).unwrap().is_none());
    }

    fn plan_inputs_refusal(
        db: &rusqlite::Connection,
        root: &Path,
        task: &str,
        actor: &str,
        binding: Option<&Value>,
    ) -> CoreResult<Option<Value>> {
        let snapshot = plan_snapshot(db, task, actor, &PlanScope::default(), binding)?;
        settle_plan_inputs(db, task, scan_plan_inputs(&snapshot, root)?.1)
    }

    #[test]
    fn plan_inputs_snapshot_rejects_file_directory_absence_and_receipt_races() {
        let (f, store, i, c) = planner();
        let file = f.0.join("file.txt");
        let dir = f.0.join("scratch");
        fs::create_dir(&dir).unwrap();
        page(&store, &i, &c, json!({"path":"scratch"}));
        fs::write(&file, "same").unwrap();
        page(&store, &i, &c, json!({"path":"file.txt"}));
        page(&store, &i, &c, json!({"path":"missing.txt"}));
        fs::remove_file(&file).unwrap();
        fs::write(&file, "same").unwrap();
        let prepare = || {
            let scope = PlanScope::default();
            let snapshot = store
                .read(|db| plan_snapshot(db, &i.task, &c.channel_id, &scope, None))
                .unwrap();
            let (entries, changed) = scan_plan_inputs(&snapshot, &f.0).unwrap();
            assert!(changed.is_empty());
            Some((
                i.clone(),
                PlanInputs {
                    snapshot,
                    scope,
                    binding: None,
                    entries,
                    changed,
                },
            ))
        };
        let commit =
            |inputs| store.write(|db| commit_plan_inputs(db, &f.0, &i, &c.channel_id, inputs));
        assert!(commit(prepare()).unwrap().is_none());
        let inputs = prepare();
        fs::write(&file, "different").unwrap();
        assert_eq!(
            commit(inputs).unwrap_err().code(),
            "plan_inputs_snapshot_changed"
        );
        fs::write(&file, "same").unwrap();
        let inputs = prepare();
        fs::write(f.0.join("missing.txt"), "created").unwrap();
        assert_eq!(
            commit(inputs).unwrap_err().code(),
            "plan_inputs_snapshot_changed"
        );
        fs::remove_file(f.0.join("missing.txt")).unwrap();
        let inputs = prepare();
        fs::create_dir(dir.join("new")).unwrap();
        assert_eq!(
            commit(inputs).unwrap_err().code(),
            "plan_inputs_snapshot_changed"
        );
        fs::remove_dir(dir.join("new")).unwrap();
        let inputs = prepare();
        page(&store, &i, &c, json!({"path":"other.txt"}));
        assert_eq!(
            commit(inputs).unwrap_err().code(),
            "plan_inputs_snapshot_changed"
        );
    }

    #[test]
    fn plan_inputs_skip_old_unrelated_listings_and_keep_explicit_or_fresh_reads() {
        let (f, store, identity, coordinator) = planner();
        let scratch = ".workspace-build/web-dev-evidence";
        fs::create_dir_all(f.0.join(scratch)).unwrap();
        fs::write(f.0.join(scratch).join("initial"), "old evidence").unwrap();
        fs::write(f.0.join("file.txt"), "before").unwrap();
        page(&store, &identity, &coordinator, json!({"path":scratch}));
        page(&store, &identity, &coordinator, json!({"path":"file.txt"}));
        let settle = || {
            store
                .write(|db| {
                    lifecycle::event_tx(
                        db,
                        "t",
                        "NATIVE_TURN_SETTLED",
                        json!({"channel_id":coordinator.channel_id,"stop_reason":"end_turn"}),
                    )
                })
                .unwrap()
        };
        let turn = settle();
        fs::write(f.0.join(scratch).join("new"), "new evidence").unwrap();
        let checks = |plan: Value| {
            store
                .read(|db| {
                    let scope = PlanScope::from_plan(&plan);
                    let snapshot = plan_snapshot(db, "t", &coordinator.channel_id, &scope, None)?;
                    Ok(scan_plan_inputs(&snapshot, &f.0)?.1)
                })
                .unwrap()
        };
        let broad = json!({"tasks":[{"scope":[".","**"]}],"verification":[["cargo","test"]]});
        assert!(checks(broad.clone()).is_empty());
        for plan in [
            json!({"tasks":[{"scope":[".workspace-build"]}]}),
            json!({"tasks":[{"scope":["."],"context":{"files":[{"path":scratch}]}}]}),
            json!({"verification":[["check","--input=./.workspace-build/web-dev-evidence"]]}),
        ] {
            assert_eq!(
                checks(plan),
                [(scratch.to_owned(), "directory_listing_changed")]
            );
        }

        assert_eq!(
            page(&store, &identity, &coordinator, json!({"path":"file.txt"}))["unchanged"],
            true
        );
        assert_eq!(
            read_state(&store, &identity, &coordinator, "file.txt", None)
                .unwrap()
                .unwrap()["planning_turn"],
            turn
        );
        fs::write(f.0.join("file.txt"), "modified").unwrap();
        assert_eq!(checks(broad.clone()), [("file.txt".into(), "changed")]);
        page(&store, &identity, &coordinator, json!({"path":"file.txt"}));
        page(&store, &identity, &coordinator, json!({"path":scratch}));
        fs::write(f.0.join(scratch).join("newer"), "newer evidence").unwrap();
        assert_eq!(
            checks(broad.clone()),
            [(scratch.to_owned(), "directory_listing_changed")]
        );

        let scope = PlanScope::from_plan(&broad);
        settle();
        let snapshot = store
            .read(|db| plan_snapshot(db, "t", &coordinator.channel_id, &scope, None))
            .unwrap();
        assert!(snapshot.receipts.is_empty());
        let inputs = PlanInputs {
            snapshot,
            scope,
            binding: None,
            entries: Vec::new(),
            changed: Vec::new(),
        };
        settle();
        let error = store
            .write(|db| {
                commit_plan_inputs(
                    db,
                    &f.0,
                    &identity,
                    &coordinator.channel_id,
                    Some((identity.clone(), inputs)),
                )
            })
            .unwrap_err();
        assert_eq!(error.code(), "plan_inputs_snapshot_changed");
    }

    #[test]
    fn plan_inputs_recheck_prior_coordinator_reads_in_the_same_checkout() {
        let (f, store, _, _) = reviewer();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let coordinator = || {
            store
                .write(|db| {
                    let owner = cortex_core::ownership::OwnerEpoch {
                        owner: "owner".into(),
                        epoch: 1,
                    };
                    let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                    channels::bind_session_tx(db, &c, "planner")?;
                    Ok(c)
                })
                .unwrap()
        };
        let old = coordinator();
        let identify = |c: &Credential| {
            store
                .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
                .unwrap()
        };
        let old_identity = identify(&old);
        fs::write(f.0.join("input.txt"), "before").unwrap();
        page(&store, &old_identity, &old, json!({"path":"input.txt"}));
        page(&store, &old_identity, &old, json!({"path":"missing.txt"}));
        store
            .write(|db| channels::revoke_tx(db, &old.channel_id))
            .unwrap();
        let new = coordinator();
        let scope = PlanScope::from_plan(&json!({"tasks":[{"scope":["input.txt","missing.txt"]}]}));
        let changed = || {
            store
                .read(|db| {
                    let snapshot = plan_snapshot(db, "t", &new.channel_id, &scope, None)?;
                    Ok(scan_plan_inputs(&snapshot, &f.0)?
                        .1
                        .into_iter()
                        .map(|(path, _)| path)
                        .collect::<Vec<_>>())
                })
                .unwrap()
        };
        fs::write(f.0.join("unrelated.txt"), "elsewhere").unwrap();
        assert!(changed().is_empty());
        fs::write(f.0.join("input.txt"), "after").unwrap();
        fs::write(f.0.join("missing.txt"), "created").unwrap();
        let stale = changed();
        assert_eq!(stale, ["input.txt", "missing.txt"]);
        let refusal = changed_plan_inputs_reply(stale);
        assert_eq!(refusal["isError"], true);
        assert_eq!(refusal["structuredContent"]["code"], "plan_inputs_changed");
        assert_eq!(refusal["structuredContent"]["recorded"], false);
        // The refusal carries ready read arguments and the owed paths outlive the
        // coordinator that received it.
        let batch = &refusal["structuredContent"]["read_batches"][0]["calls"];
        assert_eq!(batch[1]["tool"], "project_read");
        assert_eq!(batch[1]["arguments"]["path"], "missing.txt");
        let refuse = |c: &Credential| {
            store
                .write(|db| {
                    let snapshot = plan_snapshot(db, "t", &c.channel_id, &scope, None)?;
                    settle_plan_inputs(db, "t", scan_plan_inputs(&snapshot, &f.0)?.1)
                })
                .unwrap()
        };
        assert!(refuse(&new).is_some());
        store
            .write(|db| channels::revoke_tx(db, &new.channel_id))
            .unwrap();
        let new = coordinator();
        let owed = || {
            store
                .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
                .unwrap()["plan_inputs_owed"]
                .clone()
        };
        assert_eq!(owed()["outstanding"], json!(["input.txt", "missing.txt"]));
        assert_eq!(
            owed()["read_batches"][0]["calls"][0]["arguments"]["path"],
            "input.txt"
        );
        let new_identity = identify(&new);
        std::thread::sleep(std::time::Duration::from_millis(5));
        page(&store, &new_identity, &new, json!({"path":"input.txt"}));
        assert_eq!(owed()["outstanding"], json!(["missing.txt"]));
        assert_eq!(owed()["refreshed_since_refusal"], json!(["input.txt"]));
        assert_eq!(changed(), ["missing.txt"]);
        assert_eq!(
            refuse(&new).unwrap()["structuredContent"]["paths"],
            json!(["missing.txt"])
        );
        fs::remove_file(f.0.join("missing.txt")).unwrap();
        assert!(changed().is_empty());
        assert!(refuse(&new).is_none());
        assert!(owed().is_null());
    }
    fn planner() -> (Fixture, Store, Identity, Credential) {
        let (f, store, _, _) = reviewer();
        let coordinator = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                let owner = cortex_core::ownership::OwnerEpoch {
                    owner: "owner".into(),
                    epoch: 1,
                };
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "planner")?;
                Ok(c)
            })
            .unwrap();
        let identity = store
            .read(|db| {
                channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)
            })
            .unwrap();
        (f, store, identity, coordinator)
    }

    #[test]
    fn plan_inputs_first_refusal_covers_33_changes_and_retains_all_batches() {
        let (f, store, identity, coordinator) = planner();
        let paths: Vec<_> = (0..33).map(|n| format!("input-{n:02}.txt")).collect();
        for path in &paths {
            fs::write(f.0.join(path), "before").unwrap();
            page(&store, &identity, &coordinator, json!({"path":path}));
            fs::write(f.0.join(path), "after").unwrap();
        }
        let refuse = || {
            store
                .write(|db| plan_inputs_refusal(db, &f.0, "t", &coordinator.channel_id, None))
                .unwrap()
        };
        let refusal = refuse().unwrap();
        let body = &refusal["structuredContent"];
        assert_eq!(body["paths"], json!(paths));
        assert_eq!(body["more_paths_not_listed"], 0);
        let owed = store
            .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
            .unwrap();
        assert_eq!(owed["plan_inputs_owed"]["outstanding"], body["paths"]);
        assert_eq!(
            owed["plan_inputs_owed"]["read_batches"],
            body["read_batches"]
        );
        let batches = body["read_batches"].as_array().unwrap();
        assert_eq!(batches.len(), 5);
        for (batch, chunk) in batches.iter().zip(paths.chunks(8)) {
            let calls = batch["calls"].as_array().unwrap();
            assert_eq!(calls.len(), chunk.len());
            for (call, path) in calls.iter().zip(chunk) {
                assert_eq!(call["tool"], "project_read");
                assert_eq!(call["arguments"]["path"].as_str(), Some(path.as_str()));
                if path == paths.last().unwrap() {
                    let still_stale = store
                        .read(|db| {
                            changed_plan_inputs(db, &f.0, "t", &coordinator.channel_id, None)
                        })
                        .unwrap();
                    assert_eq!(still_stale, ["input-32.txt"]);
                }
                page(&store, &identity, &coordinator, call["arguments"].clone());
            }
        }
        assert!(refuse().is_none());
    }

    #[test]
    fn plan_inputs_refusal_bounds_count_and_escaped_path_bytes() {
        for (name, expected) in [(String::from("a"), 128), ("\"".repeat(200), 20)] {
            let paths: Vec<_> = (0..150).map(|n| format!("{name}{n:03}")).collect();
            let reply = changed_plan_inputs_reply(paths.clone());
            let body = &reply["structuredContent"];
            assert_eq!(body["total"], 150);
            assert_eq!(body["paths"], json!(&paths[..expected]));
            assert_eq!(body["more_paths_not_listed"], 150 - expected);
            assert_eq!(
                body["read_batches"],
                json!(cortex_core::recovery_context::plan_input_read_batches(
                    &paths[..expected]
                ))
            );
        }
    }

    /// A directory planning observation is the listing the coordinator received: an
    /// incidental metadata change (an entry created and removed again, as a busy
    /// scratch directory does) keeps it valid, a changed listing is named as such.
    #[test]
    fn directory_plan_input_binds_the_received_listing_not_its_metadata() {
        let (f, store, identity, coordinator) = planner();
        let dir = f.0.join("scratch");
        fs::create_dir(&dir).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let listed = page(&store, &identity, &coordinator, json!({"path":"scratch"}));
        assert_eq!(listed["entries"], json!(["a", "b", "c"]));
        let receipt = read_state(&store, &identity, &coordinator, "scratch", None)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["listing"]["complete"], true);
        assert_eq!(receipt["listing"]["total"], 3);
        let refuse = || {
            store
                .write(|db| plan_inputs_refusal(db, &f.0, "t", &coordinator.channel_id, None))
                .unwrap()
        };
        assert!(refuse().is_none());

        // Metadata changes, the visible entries do not.
        let before = file_identity(&dir.metadata().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("transient"), "x").unwrap();
        fs::remove_file(dir.join("transient")).unwrap();
        assert_ne!(before, file_identity(&dir.metadata().unwrap()));
        assert!(refuse().is_none());

        // A genuinely changed listing is refused with a directory-specific reason.
        fs::write(dir.join("d"), "d").unwrap();
        let refusal = refuse().unwrap();
        let body = &refusal["structuredContent"];
        assert_eq!(body["code"], "plan_inputs_changed");
        assert_eq!(body["paths"], json!(["scratch"]));
        assert_eq!(
            body["directories"],
            json!([{"path":"scratch","reason":"directory_listing_changed"}])
        );
        assert!(body["directory_message"]
            .as_str()
            .unwrap()
            .contains("directory_listing_changed"));
        // Re-reading binds the new listing and settles the input.
        page(&store, &identity, &coordinator, json!({"path":"scratch"}));
        assert!(refuse().is_none());

        // An incomplete page binds only what it received, with its explicit offset.
        page(
            &store,
            &identity,
            &coordinator,
            json!({"path":"scratch","offset":1,"limit":2}),
        );
        let receipt = read_state(&store, &identity, &coordinator, "scratch", None)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["listing"]["complete"], false);
        assert_eq!(receipt["listing"]["count"], 2);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("transient"), "x").unwrap();
        fs::remove_file(dir.join("transient")).unwrap();
        assert!(refuse().is_none());
        fs::remove_file(dir.join("a")).unwrap();
        assert_eq!(
            refuse().unwrap()["structuredContent"]["directories"][0]["reason"],
            "directory_listing_changed"
        );
        // A directory that is gone says so.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            refuse().unwrap()["structuredContent"]["directories"][0]["reason"],
            "not_a_directory"
        );
    }
    #[test]
    fn plan_input_rehash_respects_its_budget_and_refuses_special_entries() {
        let (fixture, _, _, _) = reviewer();
        let path = fixture.0.join("input");
        fs::write(&path, "original").unwrap();
        let hash = digest(b"original");
        let identity = json!(file_identity(&path.metadata().unwrap()));
        assert!(plan_input_matches(
            &fixture.0, "input", &hash, &identity, &mut 0
        ));
        assert!(!plan_input_matches(
            &fixture.0,
            "input",
            &hash,
            &Value::Null,
            &mut 4
        ));
        assert!(plan_input_matches(
            &fixture.0,
            "input",
            &hash,
            &Value::Null,
            &mut 16
        ));

        fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(!plan_input_matches(
            &fixture.0, "input", &hash, &identity, &mut 16
        ));
    }
    #[test]
    fn plan_inputs_include_inline_batched_reads_of_completed_read_only_specialists() {
        let (fixture, store, _, _) = reviewer();
        let worker = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                    [],
                )?;
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('t',1,'study','worker-explorer','Read','[]',
                '[\"src\"]','execution','running','study-assignment',NULL)",
                    [],
                )?;
                let owner = cortex_core::ownership::OwnerEpoch {
                    owner: "owner".into(),
                    epoch: 1,
                };
                let c = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    channels::Principal::Worker {
                        assignment: "study-assignment",
                    },
                )?;
                channels::bind_session_tx(db, &c, "study-session")?;
                Ok(c)
            })
            .unwrap();
        let identity = store
            .read(|db| channels::authenticate(db, &worker.channel_id, worker.secret(), true))
            .unwrap();
        fs::create_dir(fixture.0.join("src")).unwrap();
        fs::write(fixture.0.join("src/input"), "before").unwrap();
        for path in ["src/input", "src"] {
            let reply = read(&store, &identity, &worker, &json!({"path": path}), true).unwrap();
            assert_eq!(reply["structuredContent"]["path"], path);
        }
        fs::write(fixture.0.join("src/input"), "after").unwrap();
        fs::write(fixture.0.join("src/added"), "new entry").unwrap();
        let read_inputs = |actor: &str| {
            store
                .read(|db| changed_plan_inputs(db, &fixture.0, "t", actor, None))
                .unwrap()
        };
        assert!(read_inputs("planner").is_empty());
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET status='completed', result_json='{}'
                WHERE assignment_ref='study-assignment'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(read_inputs("planner"), ["src", "src/input"]);

        let coordinator = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                let owner = cortex_core::ownership::OwnerEpoch {
                    owner: "owner".into(),
                    epoch: 1,
                };
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "planner")?;
                Ok(c)
            })
            .unwrap();
        let identity = store
            .read(|db| {
                channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)
            })
            .unwrap();
        page(&store, &identity, &coordinator, json!({"path":"src/input"}));
        assert_eq!(read_inputs(&coordinator.channel_id), ["src"]);
        page(&store, &identity, &coordinator, json!({"path":"src"}));
        assert!(read_inputs(&coordinator.channel_id).is_empty());

        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='t'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(read_inputs("another-planning-channel").is_empty());
        let declared = PlanScope::from_plan(&json!({"tasks":[{"scope":["src"]}]}));
        let stale = store
            .read(|db| {
                let snapshot = plan_snapshot(db, "t", "another-planning-channel", &declared, None)?;
                // Both paths retain their observed identities when the next
                // proposal explicitly places them in scope.
                Ok(snapshot.receipts.len())
            })
            .unwrap();
        assert_eq!(stale, 2);
    }
    /// Follows next_offset/next_column from `(offset, column)` to the end of the
    /// file: the raw text returned, the page count and the last page.
    fn follow(
        store: &Store,
        i: &Identity,
        c: &Credential,
        path: &str,
        (mut offset, mut column): (Value, Value),
    ) -> (String, usize, Value) {
        let (mut text, mut pages) = (String::new(), 0);
        loop {
            let r = page(
                store,
                i,
                c,
                json!({"path":path,"offset":offset,"column":column,"line_numbers":false}),
            );
            pages += 1;
            text.push_str(r["content"].as_str().unwrap());
            if r["next_offset"].is_null() {
                return (text, pages, r);
            }
            if r["next_column"].is_null() {
                assert_eq!(r["truncated_lines"], json!([]));
                column = json!(1);
            } else {
                // A cut line ends its page and is continued, never skipped.
                assert_eq!(r["truncated_lines"], json!([r["end_line"]]));
                assert_eq!(r["next_offset"], r["end_line"]);
                column = r["next_column"].clone();
            }
            offset = r["next_offset"].clone();
        }
    }
    /// Following next_offset and next_column returns every character of a file
    /// whose lines exceed one segment (by length, and by the inline byte budget of
    /// escaped control characters), and only that contiguous read is coverage.
    #[test]
    fn long_lines_are_read_whole_by_segments_and_only_then_count_as_coverage() {
        let (f, store, i, c) = reviewer();
        let long = format!(
            "{{\n\"ledger\":\"{}\"\n{}\n}}",
            "é0123456789".repeat(450),
            "\u{1}".repeat(2500)
        );
        fs::write(f.0.join("ledger.json"), &long).unwrap();
        fs::write(f.0.join("skipped.json"), &long).unwrap();
        let hash = digest(long.as_bytes());
        let first = page(&store, &i, &c, json!({"path":"ledger.json"}));
        assert_eq!(first["read_coverage_complete"], false);
        assert!(first["full_content_sha256"].is_null());
        let (text, pages, last) = follow(&store, &i, &c, "ledger.json", (json!(1), json!(1)));
        assert_eq!(text, long, "every byte is returned exactly once");
        assert!(pages > 4, "{pages}");
        assert_eq!(last["read_coverage_complete"], true);
        assert_eq!(last["full_content_sha256"], json!(hash));
        // The reviewer's advertised project_read schema accepts the continuation.
        let tools = cortex_engine::schema::catalogue(
            "worker",
            Some("worker-code-reviewer"),
            Some("review"),
        )
        .unwrap();
        let schema = &tools.iter().find(|t| t["name"] == "project_read").unwrap()["inputSchema"];
        let args = json!({"path":"ledger.json","offset":2,"column":2001});
        cortex_engine::schema::validate(schema, &args).unwrap();
        assert!(cortex_engine::schema::validate(schema, &json!({"path":"a","column":0})).is_err());
        // A numbered continuation keeps the line's own number.
        let numbered = page(
            &store,
            &i,
            &c,
            json!({"path":"ledger.json","offset":2,"column":2001}),
        );
        assert!(numbered["content"].as_str().unwrap().starts_with("2\t"));
        assert_eq!(numbered["start_column"], 2001);
        let repeated = page(&store, &i, &c, args);
        assert_eq!(repeated["unchanged"], true);
        assert_eq!(repeated["start_column"], 2001);
        // A column past the end of its line is refused.
        let past = read(
            &store,
            &i,
            &c,
            &json!({"path":"ledger.json","offset":1,"column":3}),
            false,
        );
        assert_eq!(past.unwrap_err().code(), "invalid_arguments");
        // The other copy: the first page, then every page after a gap in line 2.
        let cut = page(&store, &i, &c, json!({"path":"skipped.json"}));
        assert_eq!(
            (cut["truncated_lines"].clone(), cut["next_column"].clone()),
            (json!([2]), json!(2001))
        );
        let (_, _, rest) = follow(&store, &i, &c, "skipped.json", (json!(2), json!(3000)));
        assert_eq!(rest["read_coverage_complete"], false);
        assert!(rest["full_content_sha256"].is_null());
        store
            .write(|db| {
                let file = |path: &str| json!({"path":path,"change":"written","current_sha256":hash});
                lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"ar","node":"_review_1",
                    "packet":{"changed_files":{"files":[file("ledger.json"),file("skipped.json")],"total":2,"complete":true},
                    "read_scope_covers_change":true,"outside_read_scope":[]}}))?;
                Ok(())
            })
            .unwrap();
        let missing = store
            .read(|db| {
                completion::review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"}))
            })
            .unwrap();
        assert_eq!(
            missing,
            vec![
                json!({"path":"skipped.json","reason":"current complete read is missing or stale"})
            ]
        );
    }
    #[test]
    fn project_read_guard_distinguishes_pages_and_long_line_continuations() {
        use crate::native_turn_guard::{
            call_key, Outcome, TurnGuard, TurnLimits, REPEATED_RESULT_LIMIT,
        };
        let (f, store, i, c) = reviewer();
        let count = REPEATED_RESULT_LIMIT + 4;
        for (path, text, explicit) in [
            ("lines.txt", "equal\n".repeat(count), true),
            ("columns.txt", "a".repeat(2000 * count), true),
            ("implicit.txt", "a".repeat(2000 * count), false),
        ] {
            fs::write(f.0.join(path), &text).unwrap();
            let guard = TurnGuard::new(TurnLimits::default(), true);
            let mut args = json!({"path":path,"offset":1,"limit":1,"line_numbers":false});
            let mut actual = String::new();
            let mut pages = 0;
            loop {
                let call = guard.enter("project_read").unwrap();
                let reply = read(&store, &i, &c, &args, false).unwrap();
                call.finish(
                    "project_read",
                    call_key("project_read", &args),
                    Outcome::Result(&reply),
                );
                assert!(guard.take_trip().is_none(), "{path} page {pages}");
                let page = &reply["structuredContent"];
                actual.push_str(page["content"].as_str().unwrap());
                pages += 1;
                assert!(pages <= count * 2);
                if page["next_offset"].is_null() {
                    break;
                }
                args["offset"] = page["next_offset"].clone();
                if explicit && page["next_column"].is_number() {
                    args["column"] = page["next_column"].clone();
                }
            }
            assert!(pages > REPEATED_RESULT_LIMIT);
            assert_eq!(actual, text);
        }
    }

    #[test]
    fn partial_read_batch_guard_counts_repeats_at_the_delivered_column() {
        use crate::native_turn_guard::{
            call_key, refusal_key, Outcome, TurnGuard, TurnLimits, REPEATED_REFUSAL_LIMIT,
        };
        let (f, store, i, c) = reviewer();
        let pages = REPEATED_REFUSAL_LIMIT + 2;
        let text = "a".repeat(2000 * pages);
        fs::write(f.0.join("long.txt"), &text).unwrap();
        let tools = cortex_engine::schema::catalogue(
            "worker",
            Some("worker-code-reviewer"),
            Some("review"),
        )
        .unwrap();
        let schema = &tools.iter().find(|t| t["name"] == "read_batch").unwrap()["inputSchema"];
        let guard = TurnGuard::new(TurnLimits::default(), true);
        let mut actual = String::new();
        for n in 0..pages + REPEATED_REFUSAL_LIMIT {
            let id = if n < pages {
                "page".to_owned()
            } else {
                format!("repeat-{n}")
            };
            let column = (n >= pages).then_some(1);
            let args = json!({"calls":[
                {"id":id,"tool":"project_read","arguments":{"path":"long.txt","offset":1,"column":column,"line_numbers":false,"force_full":n >= pages}},
                {"id":"bad","tool":"project_read","arguments":{"path":"long.txt","offset":1,"column":1000000}}
            ]});
            cortex_engine::schema::validate(schema, &args).unwrap();
            crate::native_batch::preflight(&tools, &args).unwrap();
            let call = guard.enter("read_batch").unwrap();
            let page = read(&store, &i, &c, &args["calls"][0]["arguments"], true).unwrap();
            let error = read(&store, &i, &c, &args["calls"][1]["arguments"], true).unwrap_err();
            assert_eq!(error.code(), "invalid_arguments");
            let data = &page["structuredContent"];
            if n < pages {
                assert_eq!(data["start_column"], 1 + n * 2000);
                actual.push_str(data["content"].as_str().unwrap());
            } else {
                // After full coverage, repeated first pages count despite new labels.
                assert_eq!(data["start_column"], 1);
            }
            let reply = json!({"isError":true,"structuredContent":{"outcome":"incomplete","results":[
                {"id":id,"tool":"project_read","status":"ok","result":data},
                {"id":"bad","tool":"project_read","status":"error","error":{"code":error.code()}}
            ]}});
            let key = refusal_key("read_batch", &args, &reply, call_key("read_batch", &args));
            call.finish("read_batch", key, Outcome::Refused("tool_error"));
            if n + 1 < pages + REPEATED_REFUSAL_LIMIT {
                assert!(guard.take_trip().is_none());
            }
        }
        assert_eq!(actual, text);
        assert_eq!(guard.take_trip().unwrap().rule, "tool_loop");
    }

    /// Reviewers 2026-11-26 (two stores) were ended as `tool_loop` after 12 identical
    /// `project_read` results: a script followed only `next_offset`, which stays on a line
    /// longer than one page, so the same call returned the same page. Without `column`
    /// the call now continues that line.
    #[test]
    fn following_only_next_offset_advances_through_a_long_line() {
        let (f, store, i, c) = reviewer();
        let line = (0..9000)
            .map(|n| char::from(b'a' + (n % 26) as u8))
            .collect::<String>();
        fs::write(f.0.join("min.json"), format!("{line}\nend\n")).unwrap();
        let mut offset = json!(1);
        let (mut text, mut pages) = (String::new(), 0);
        while !offset.is_null() {
            let v = page(
                &store,
                &i,
                &c,
                json!({"path":"min.json","offset":offset,"line_numbers":false}),
            );
            text.push_str(v["content"].as_str().unwrap());
            offset = v["next_offset"].clone();
            pages += 1;
            assert!(pages < 20, "reads must advance");
        }
        assert_eq!(text, format!("{line}\nend\n"));
        assert!(pages > 2);
    }
    /// Owner store 2026-11: a packet named `review_lines` [242,254] for a 253-line
    /// file (a final newline counted as a phantom line 254), and no read could cover
    /// it. Ranges now end at the last line project_read reports.
    #[test]
    fn review_lines_end_at_the_last_line_project_read_reports() {
        let (f, store, i, c) = reviewer();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&f.0)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let lines: String = (1..=40).map(|n| format!("line {n}\n")).collect();
        fs::write(f.0.join("a.txt"), &lines).unwrap();
        git(&["init", "-q"]);
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]).trim().to_owned();
        fs::write(
            f.0.join("a.txt"),
            lines.replace("line 40\n", "line forty\n"),
        )
        .unwrap();
        let current = fs::read(f.0.join("a.txt")).unwrap();
        let ranges =
            review_line_ranges(&mut ReviewGit::new(), &f.0, &base, "a.txt", &current).unwrap();
        assert_eq!(ranges, vec![[37, 40]]);
        let mut capped = ReviewGit {
            remaining: 8,
            ..ReviewGit::new()
        };
        assert!(review_line_ranges(&mut capped, &f.0, &base, "a.txt", &current).is_none());
        assert_eq!(capped.remaining, 0);
        let mut expired = ReviewGit {
            deadline: std::time::Instant::now(),
            ..ReviewGit::new()
        };
        assert!(review_line_ranges(&mut expired, &f.0, &base, "a.txt", &current).is_none());
        let last = page(
            &store,
            &i,
            &c,
            json!({"path":"a.txt","offset":37,"limit":4}),
        );
        assert_eq!(last["total_lines"], 40);
        assert_eq!(last["end_line"], 40);
        assert!(last["next_offset"].is_null());

        let changed = lines
            .replace("line 10\n", "ten\n")
            .replace("line 20\n", "twenty\n");
        fs::write(f.0.join("a.txt"), &changed).unwrap();
        let mut packet = json!({"changed_files":{"required":1,"files":[{
            "path":"a.txt","change":"modified","required":true,"current_sha256":digest(changed.as_bytes())
        }]}});
        let exact = [[7, 13], [17, 23]];
        let required = add_review_lines(&f.0, Some(&base), &mut packet);
        assert_eq!(
            required,
            Some(review_read_windows(changed.as_bytes(), &exact).0)
        );
        let file = &packet["changed_files"]["files"][0];
        assert_eq!(file["review_lines"], json!(exact));
        assert_eq!(file["read_windows"], json!([[7, 23]]));
        let guidance = packet["changed_files"]["review_lines_guidance"]
            .as_str()
            .unwrap();
        assert!(guidance.contains("advertised page maximum"));
        assert!(guidance.contains("next_offset") && guidance.contains("next_column"));
        assert_eq!(
            add_review_lines(&f.0, None, &mut packet),
            Some(changed.len())
        );
        assert!(packet["changed_files"]["files"][0]
            .get("read_windows")
            .is_none());
    }
    /// Owner stores 2026-11: a changed woff2 font could never be covered (a binary
    /// read recorded nothing), and batched pages over the inline bound were not
    /// recorded although the read claimed coverage, so reviews looped on
    /// `review_file_coverage_required`.
    /// An image is delivered as an image block from a project path and from an
    /// absolute host path; one above the limit is refused; a PDF returns text or
    /// a clear note, never raw bytes.
    #[test]
    fn images_and_pdfs_are_delivered_within_the_size_limit() {
        let (f, store, i, c) = reviewer();
        let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
        let jpeg = [&[255u8, 216, 255][..], &[0u8; 32]].concat();
        let huge = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; IMAGE_LIMIT]].concat();
        fs::write(f.0.join("shot.png"), &png).unwrap();
        fs::write(f.0.join("photo.jpg"), &jpeg).unwrap();
        fs::write(f.0.join("huge.png"), &huge).unwrap();
        fs::write(f.0.join("doc.pdf"), b"%PDF-1.4\n1 0 obj<<>>endobj\n").unwrap();
        for name in ["shot.png", "photo.jpg"] {
            let direct = read(&store, &i, &c, &json!({"path":name}), false).unwrap();
            let block = direct["content"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["type"] == "image")
                .unwrap()
                .clone();
            assert!(block["mimeType"].as_str().unwrap().starts_with("image/"));
            // The absolute host route returns the same block.
            let host = host_read(&json!({"path":f.0.join(name)})).unwrap();
            assert!(
                host["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b == &block),
                "{name}"
            );
            assert_eq!(host["structuredContent"]["host"], true);
        }
        let err = read(&store, &i, &c, &json!({"path":"huge.png"}), false).unwrap_err();
        assert_eq!(err.code(), "file_too_large");
        let err = host_read(&json!({"path":f.0.join("huge.png")})).unwrap_err();
        assert_eq!(err.code(), "file_too_large");
        for reply in [
            read(&store, &i, &c, &json!({"path":"doc.pdf"}), false).unwrap(),
            host_read(&json!({"path":f.0.join("doc.pdf")})).unwrap(),
        ] {
            let v = &reply["structuredContent"];
            assert_eq!(v["mime"], "application/pdf");
            assert!(v["note"].as_str().unwrap().contains("PDF"));
            assert!(reply["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b["type"] == "text"));
        }
    }

    #[test]
    fn binary_image_and_batched_reads_record_only_what_they_returned() {
        let (f, store, i, c) = reviewer();
        let font = b"wOF2\x00\x01\xff\xfe".repeat(2000);
        let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
        let encoded = format!("{}\n", "QUJDRA==".repeat(12)).repeat(400);
        let text: String = (1..=300)
            .map(|n| format!("{n:>4} {}\n", "x".repeat(60)))
            .collect();
        for (name, body) in [
            ("font.woff2", font.as_slice()),
            ("logo.png", png.as_slice()),
            ("blob.txt", encoded.as_bytes()),
            ("code.rs", text.as_bytes()),
        ] {
            fs::write(f.0.join(name), body).unwrap();
        }
        let state = |path: &str| read_state(&store, &i, &c, path, None).unwrap();
        // A binary read is hash-bound coverage, single or batched.
        let reply = read(&store, &i, &c, &json!({"path":"font.woff2"}), true).unwrap();
        assert_eq!(reply["structuredContent"]["binary"], true);
        assert_eq!(reply["structuredContent"]["read_coverage_complete"], true);
        assert_eq!(state("font.woff2").unwrap()["content"], "binary");
        assert_eq!(state("font.woff2").unwrap()["sha256"], digest(&font));
        // The batch refuses an image reply, so a batched image read grants nothing;
        // a direct read, which shows the image, is hash-bound coverage.
        read(&store, &i, &c, &json!({"path":"logo.png"}), true).unwrap();
        assert!(state("logo.png").is_none());
        let direct = read(&store, &i, &c, &json!({"path":"logo.png"}), false).unwrap();
        assert!(direct["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["type"] == "image"));
        assert_eq!(state("logo.png").unwrap()["content"], "image");
        // A batched page is cut to fit the inline item bound (the batch defers a
        // larger one, which would record nothing), so even an oversized request
        // (limit 300, default 2000) is delivered and recorded; the rest is the
        // next page. Review coverage through read_batch never silently drops.
        let r = read(&store, &i, &c, &json!({"path":"code.rs","limit":300}), true).unwrap();
        let v = &r["structuredContent"];
        assert!(serde_json::to_vec(v).unwrap().len() <= crate::native_batch::ITEM_BYTES);
        assert!(v["coverage_recorded"].is_null());
        assert!(v["next_offset"].is_number());
        assert!(!state("code.rs").unwrap()["lines"]
            .as_array()
            .unwrap()
            .is_empty());
        // Following next_offset page by page completes the coverage.
        let mut offset = json!(1);
        loop {
            let r = read(
                &store,
                &i,
                &c,
                &json!({"path":"code.rs","offset":offset,"limit":300}),
                true,
            )
            .unwrap();
            let v = &r["structuredContent"];
            assert!(v["coverage_recorded"].is_null());
            if v["next_offset"].is_null() {
                assert_eq!(v["read_coverage_complete"], true);
                break;
            }
            offset = v["next_offset"].clone();
        }
        assert_eq!(state("code.rs").unwrap()["complete"], true);
        // Once complete, a later deferred page still claims that recorded coverage.
        let r = read(&store, &i, &c, &json!({"path":"code.rs","limit":300}), true).unwrap();
        assert_eq!(r["structuredContent"]["read_coverage_complete"], true);
        // The packet marks content without reviewable text; review needs no text read
        // of it, and an approval records it as an unverified limit instead.
        let file = |path: &str, bytes: &[u8]| json!({"path":path,"change":"added","current_sha256":digest(bytes)});
        let mut packet = json!({"changed_files":{"files":[file("font.woff2",&font),file("logo.png",&png),
            file("blob.txt",encoded.as_bytes()),file("code.rs",text.as_bytes()),
            {"path":"stale.bin","change":"added","current_sha256":"0".repeat(64)}],"total":5,"complete":true},
            "read_scope_covers_change":true,"outside_read_scope":[]});
        fs::write(f.0.join("stale.bin"), [0u8, 1, 2]).unwrap();
        let _ = add_review_lines(&f.0, None, &mut packet);
        let kinds: Vec<Value> = packet["changed_files"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["review_content"].clone())
            .collect();
        // Content is classified only when its bytes are the packet's current bytes.
        assert_eq!(
            kinds,
            vec![
                json!("binary"),
                json!("image"),
                json!("opaque"),
                Value::Null,
                Value::Null
            ]
        );
        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_PACKET",
                    json!({"assignment_ref":"ar","node":"_review_1","packet":packet}),
                )?;
                Ok(())
            })
            .unwrap();
        let missing = store
            .read(|db| {
                completion::review_coverage_missing_tx(db, "t", "ar", &json!({"verdict":"APPROVE"}))
            })
            .unwrap();
        assert_eq!(
            missing,
            vec![json!({"path":"stale.bin","reason":"current complete read is missing or stale"})]
        );
        let limits = store
            .read(|db| completion::review_change_set_limits_tx(db, "t", "ar"))
            .unwrap();
        assert_eq!(limits.len(), 1, "{limits:?}");
        assert_eq!(limits[0]["outcome"], "unverified");
        // The shown image is reviewed; the font and the encoded blob are not text.
        assert_eq!(limits[0]["paths"], json!(["font.woff2", "blob.txt"]));
    }
}
#[cfg(test)]
mod recovery_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "file-recovery-{}",
                crate::native_effects::identity().unwrap()
            ));
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            Self(root)
        }
        fn open(&self) -> Store {
            Store::open(
                ProjectKey::new(&self.0, StoreChannel::Dev).unwrap(),
                OpenMode::Initialize,
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn staged_write_rechecks_parent_contents_and_pending_intent() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let root = &fixture.0;
        let owner = TaskMachine::new(&store)
            .create("t", "Work", "owner")
            .unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src/**\"]','execution','running','a',NULL)", [])?;
            let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &c, "engine")?;
            Ok(c)
        }).unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let file = root.join("src/file");
        let stage = |key: &str| {
            let args = json!({"request_key":key,"path":"src/file","edits":[{"old_string":"old","new_string":"new"}]});
            let ProjectStep::Write(plan) = begin_bound(
                &store,
                &i,
                &c,
                "project_edit",
                &args,
                false,
                root,
                false,
                None,
            )
            .unwrap() else {
                panic!("expected an edit intent");
            };
            plan.stage().unwrap()
        };
        fs::write(&file, "old").unwrap();
        let edit = stage("replace");
        fs::write(&file, "changed").unwrap();
        assert_eq!(
            edit.publish(&store).unwrap_err().code(),
            "gateway_stale_read"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed");
        fs::write(&file, "old").unwrap();
        let edit = stage("parent");
        fs::rename(root.join("src"), root.join("prev")).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::hard_link(root.join("prev/file"), &file).unwrap();
        assert_eq!(
            edit.publish(&store).unwrap_err().code(),
            "gateway_stale_read"
        );
        assert_eq!(fs::read_dir(root.join("prev")).unwrap().count(), 1);
        let edit = stage("recovered");
        recover_files(&store).unwrap();
        assert_eq!(
            edit.publish(&store).unwrap_err().code(),
            "file_intent_changed"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "old");
        stage("success").publish(&store).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(fs::read_to_string(root.join("prev/file")).unwrap(), "old");
        assert_eq!(fs::read_dir(root.join("src")).unwrap().count(), 1);
    }
    /// A writing worker's file write to a project rule file is refused with its own
    /// code unless the owner lifted it; an ancestor directory and other files stay writable.
    #[test]
    fn rule_files_are_writable_unless_the_owner_denies_them() {
        let f = Fixture::new();
        let store = f.open();
        TaskMachine::new(&store)
            .create("t", "Implement the parser", "owner")
            .unwrap();
        let i = Identity {
            read_only: false,
            task: "t".into(),
            attempt: "a".into(),
            principal: "worker".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some("worker-backend-dev".into()),
            stage: Some("execution".into()),
            assignment: Some("as".into()),
            session: None,
        };
        let check = |path: &'static str| {
            let i = i.clone();
            store
                .write(move |db| writable(db, &i, Some(path)))
                .err()
                .map(|e| e.code())
        };
        // Rule files carry no default protection (owner decision 2026-11-23); only an
        // owner deny-write protects one, and allow-write lifts it again.
        for path in [
            "AGENTS.md",
            ".claude/settings.json",
            "docs/project/verification.md",
            "docs",
            "src/lib.rs",
        ] {
            assert_eq!(check(path), None, "{path}");
        }
        store
            .write(|db| {
                lifecycle::event_tx(db, "t", "USER_STEERING",
                    json!({"text":"deny-write: AGENTS.md","deny_write":["AGENTS.md"],"request":"d"}))?;
                Ok(())
            })
            .unwrap();
        assert_eq!(check("AGENTS.md"), Some("write_denied"));
        store
            .write(|db| {
                lifecycle::event_tx(db, "t", "USER_STEERING",
                    json!({"text":"allow-write: AGENTS.md","allow_write":["AGENTS.md"],"request":"m"}))?;
                Ok(())
            })
            .unwrap();
        assert_eq!(check("AGENTS.md"), None);
    }
    #[test]
    fn restart_reconciles_after_before_and_diverged_without_replaying() {
        let f = Fixture::new();
        let store = f.open();
        TaskMachine::new(&store)
            .create("t", "recovery", "owner")
            .unwrap();
        for (key, disk) in [("after", "new"), ("before", "old"), ("diverged", "other")] {
            fs::write(f.0.join(key), disk).unwrap();
            let intent = json!({"complete":false,"path":key,"before_sha256":digest(b"old"),"after_sha256":digest(b"new"),
                "reply":crate::native_sources::reply(json!({"sha256":digest(b"new"),"outcome":"written"}))});
            store.write(|db| { db.execute("INSERT INTO runtime_requests VALUES ('t',?,'old-channel','project_edit','bound',?)",
                (key,intent.to_string()))?; Ok(()) }).unwrap();
        }
        // The durable store is really closed and reopened; no old credentials
        // or in-memory read coverage are needed by runtime reconciliation.
        drop(store);
        let store = f.open();
        recover_files(&store).unwrap();
        recover_files(&store).unwrap();
        let rows: Vec<(String, Value)> = store
            .read(|db| {
                Ok(db
                    .prepare(
                        "SELECT request_key,result_json FROM runtime_requests ORDER BY request_key",
                    )?
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap(),
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(rows[0].1["complete"], true);
        assert_eq!(
            rows[0].1["reply"]["structuredContent"]["outcome"],
            "written"
        );
        assert_eq!(rows[1].1["complete"], true);
        assert_eq!(
            rows[1].1["reply"]["structuredContent"]["outcome"],
            "unchanged"
        );
        assert_eq!(rows[2].1["complete"], false);
        for (key, disk) in [("after", "new"), ("before", "old"), ("diverged", "other")] {
            assert_eq!(fs::read_to_string(f.0.join(key)).unwrap(), disk);
        }
        let count: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='NATIVE_PROJECT_RECONCILED'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(count, 2);
    }
    #[test]
    fn legacy_alias_and_missing_observations_stay_unknown() {
        let f = Fixture::new();
        let store = f.open();
        TaskMachine::new(&store)
            .create("t", "recovery", "owner")
            .unwrap();
        fs::write(f.0.join("target"), "new").unwrap();
        std::os::unix::fs::symlink("target", f.0.join("alias")).unwrap();
        for (key, intent) in [
            ("legacy", json!({"complete":false})),
            (
                "alias",
                json!({"complete":false,"path":"alias","before_sha256":digest(b"old"),"after_sha256":digest(b"new"),"reply":{"structuredContent":{"sha256":digest(b"new")}}}),
            ),
            (
                "absent",
                json!({"complete":false,"path":"not-created/child","before_sha256":"absent","after_sha256":digest(b"new"),"reply":{"structuredContent":{"sha256":digest(b"new")}}}),
            ),
        ] {
            store.write(|db|{db.execute("INSERT INTO runtime_requests VALUES ('t',?,'old-channel','project_write','bound',?)",(key,intent.to_string()))?;Ok(())}).unwrap();
        }
        recover_files(&store).unwrap();
        let count:i64=store.read(|db|Ok(db.query_row("SELECT count(*) FROM runtime_requests WHERE json_extract(result_json,'$.complete')=1",[],|r|r.get(0))?)).unwrap();
        assert_eq!(count, 1); // absent is observed unchanged, not created
        assert!(!f.0.join("not-created").exists());
        assert_eq!(fs::read_to_string(f.0.join("target")).unwrap(), "new");
    }
}
pub(super) fn recover_files(store: &Store) -> CoreResult<()> {
    for row in store.pending_file_edits()? {
        reconcile_file(
            store,
            &row.task,
            &row.actor,
            &row.request,
            &serde_json::from_str(&row.result)?,
        )?;
    }
    Ok(())
}
/// Read-only read of an absolute host path (outside the project checkout too).
/// It is plain paging: no read coverage is recorded, so it never authorizes a write.
/// Cortex live store files stay sealed.
fn host_read(args: &Value) -> CoreResult<Value> {
    let path = Path::new(text(args, "path")?);
    if path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return Err(CoreError::Refused("private_or_invalid_path"));
    }
    let real = path
        .canonicalize()
        .map_err(|_| CoreError::Refused("file_missing"))?;
    if crate::native_engine_policy::live_store_file(&real)
        || crate::native_engine_policy::live_store_file(path)
    {
        return Err(CoreError::Refused("cortex_live_store"));
    }
    let start = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(2000).clamp(1, 2000) as usize;
    if real.is_dir() {
        let mut entries = fs::read_dir(&real)?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        let total = entries.len();
        let mut selected = Vec::new();
        for entry in entries.into_iter().skip(start - 1).take(limit) {
            selected.push(entry);
            if serde_json::to_vec(&selected)?.len() > 8000 {
                selected.pop();
                break;
            }
        }
        let next = if start - 1 + selected.len() < total {
            json!(start + selected.len())
        } else {
            Value::Null
        };
        return Ok(crate::native_sources::reply(
            json!({"path":path,"host":true,"entries":selected,"total_entries":total,"next_offset":next}),
        ));
    }
    let mut data = Vec::new();
    File::open(&real)?
        .take(64 * 1024 * 1024)
        .read_to_end(&mut data)?;
    let hash = digest(&data);
    if let Some(mime) = mime(&data) {
        if data.len() > IMAGE_LIMIT {
            return Err(CoreError::Refused("file_too_large"));
        }
        let mut r = crate::native_sources::reply(
            json!({"path":path,"host":true,"mime":mime,"sha256":hash,"size_bytes":data.len()}),
        );
        r["content"].as_array_mut().unwrap().push(json!({"type":"image","mimeType":mime,"data":base64::engine::general_purpose::STANDARD.encode(&data)}));
        return Ok(r);
    }
    if is_pdf(&data) {
        return pdf_reply(
            args,
            json!({"path":path,"host":true,"sha256":hash,"size_bytes":data.len()}),
            &data,
            20000,
        );
    }
    let Ok(text_data) = String::from_utf8(data.clone()) else {
        return Ok(crate::native_sources::reply(
            json!({"path":path,"host":true,"binary":true,"size_bytes":data.len(),"sha256":hash}),
        ));
    };
    let numbered = args["line_numbers"].as_bool().unwrap_or(true);
    let (out, shown, total) = page_lines(&text_data, start, limit, 20000, numbered);
    let next = if start - 1 + shown < total {
        json!(start + shown)
    } else {
        Value::Null
    };
    Ok(crate::native_sources::reply(
        json!({"path":path,"host":true,"content":out,"total_lines":total,
        "complete":next.is_null() && start == 1,"next_offset":next}),
    ))
}
#[allow(clippy::too_many_arguments)]
pub(super) fn execute(
    store: &Store,
    i: &Identity,
    c: &Credential,
    name: &str,
    args: &Value,
    batched: bool,
    root: &Path,
    scoped: bool,
) -> CoreResult<Value> {
    execute_bound(store, i, c, name, args, batched, root, scoped, None)
}

/// A queued mutation's own request lifetime: cancellation, or expiry of its
/// launch budget, before the first file effect is a terminal refusal recorded
/// under the request key (never a later, unannounced effect).
fn lifetime_refusal(wire: Option<&cortex_engine::broker::CommandRequest>) -> Option<&'static str> {
    wire.and_then(|wire| wire.refusal()).map(|code| match code {
        "command_request_expired_before_start" => "request_expired_before_effect",
        "command_ingress_overloaded_before_start" => "request_overloaded_before_effect",
        _ => "request_cancelled_before_effect",
    })
}

fn lifetime_denial(code: &str, binding: Option<&Value>) -> Value {
    let mut receipt = json!({"complete":true, "reply":crate::native_tool_errors::reply(code)});
    if let Some(binding) = binding {
        receipt["checkout"] = binding.clone();
    }
    receipt
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_bound(
    store: &Store,
    i: &Identity,
    c: &Credential,
    name: &str,
    args: &Value,
    batched: bool,
    root: &Path,
    scoped: bool,
    wire: Option<&cortex_engine::broker::CommandRequest>,
) -> CoreResult<Value> {
    match begin_bound(store, i, c, name, args, batched, root, scoped, wire)? {
        ProjectStep::Reply(value) => Ok(value),
        ProjectStep::Write(plan) => plan.stage()?.publish(store),
    }
}

pub(super) enum ProjectStep {
    Reply(Value),
    Write(Box<WritePlan>),
}

#[allow(clippy::too_many_arguments)]
pub(super) fn begin_bound(
    store: &Store,
    i: &Identity,
    c: &Credential,
    name: &str,
    args: &Value,
    batched: bool,
    root: &Path,
    scoped: bool,
    wire: Option<&cortex_engine::broker::CommandRequest>,
) -> CoreResult<ProjectStep> {
    let binding = if scoped && root != store.key().checkout_root() {
        let value =
            checkout_binding(store, i)?.ok_or(CoreError::Refused("worktree_binding_invalid"))?;
        if value["root"].as_str().map(Path::new) != Some(root) {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        Some(value)
    } else {
        None
    };
    if crate::native_search::is_search(name) {
        return crate::native_search::run(root, name, args).map(ProjectStep::Reply);
    }
    if name == "project_read" {
        if args["path"].as_str().is_some_and(|p| p.starts_with('/')) {
            return host_read(args).map(ProjectStep::Reply);
        }
        if scoped {
            return read_at(store, i, c, args, batched, root, binding.as_ref())
                .map(ProjectStep::Reply);
        }
        return read(store, i, c, args, batched).map(ProjectStep::Reply);
    }
    if name == "read_large_output" {
        return crate::native_commands::read_output(store, i, c, args, batched)
            .map(ProjectStep::Reply);
    }
    let mut failed_field: Option<String> = None;
    let result = execute_inner(
        store,
        i,
        c,
        name,
        args,
        &mut failed_field,
        root,
        scoped,
        binding.as_ref(),
        wire,
    );
    // A failed match returns the current page and sha inline; delivering it is a
    // read of the current bytes, so the next edit needs no separate project_read.
    let page = match (&result, name, args["path"].as_str()) {
        (Err(e), "project_edit", Some(path))
            if matches!(
                e.code(),
                "gateway_edit_not_found" | "gateway_edit_not_unique"
            ) =>
        {
            let page_root = if scoped {
                root
            } else {
                store.key().checkout_root()
            };
            read_at(
                store,
                i,
                c,
                &json!({"path":path,"line_numbers":false}),
                false,
                page_root,
                binding.as_ref(),
            )
            .ok()
        }
        _ => None,
    };
    let error_reply = |error: &CoreError| {
        let mut reply = match &failed_field {
            Some(field) => crate::native_tool_errors::reply_at(error.code(), field),
            None => crate::native_tool_errors::core_detail(error)
                .unwrap_or_else(|| file_error(error.code())),
        };
        if let Some(page) = &page {
            if let Some(detail) = reply.get_mut("structuredContent").filter(|d| d.is_object()) {
                detail["current_read"] = page["structuredContent"].clone();
            }
            if let (Some(items), Some(extra)) =
                (reply["content"].as_array_mut(), page["content"].as_array())
            {
                items.extend(extra.iter().cloned());
            }
        }
        reply
    };
    if let (Err(e), Some(key)) = (&result, args["request_key"].as_str()) {
        if matches!(name, "project_write" | "project_edit") {
            let hash = digest(&serde_json::to_vec(&json!([name, args]))?);
            let reply = error_reply(e);
            store.write(|db| {
                let mut receipt = json!({"complete":true,"reply":reply});
                if let Some(binding) = &binding {
                    receipt["checkout"] = binding.clone();
                }
                db.execute(
                    "INSERT OR IGNORE INTO runtime_requests VALUES (?,?,?,?,?,?)",
                    (&i.task, key, &c.channel_id, name, hash, receipt.to_string()),
                )?;
                Ok(())
            })?;
        }
    }
    match result {
        Err(e) if failed_field.is_some() => Ok(ProjectStep::Reply(error_reply(&e))),
        Err(e)
            if matches!(
                e.code(),
                "gateway_read_required"
                    | "gateway_complete_read_required"
                    | "gateway_stale_read"
                    | "gateway_write_conflict"
            ) =>
        {
            Ok(ProjectStep::Reply(file_error(e.code())))
        }
        other => other,
    }
}
#[allow(clippy::too_many_arguments)]
fn execute_inner(
    store: &Store,
    i: &Identity,
    c: &Credential,
    name: &str,
    args: &Value,
    failed_field: &mut Option<String>,
    root: &Path,
    scoped: bool,
    binding: Option<&Value>,
    wire: Option<&cortex_engine::broker::CommandRequest>,
) -> CoreResult<ProjectStep> {
    if name == "command_status" {
        return crate::native_command_handles::status(
            store,
            &i.task,
            &c.channel_id,
            text(args, "tool_call_ref")?,
        )
        .map(ProjectStep::Reply);
    }
    if name == "access_request" {
        let paths: Vec<String> = serde_json::from_value(args["paths"].clone())?;
        let value = store.write(|db| {
            lifecycle::request_tx(
                db,
                &i.task,
                &format!("native-access-input:{}", c.channel_id),
                text(args, "request_key")?,
                "access_request",
                args,
                || {
                    authorize(db, i, c, None)?;
                    policy::request_access_tx(
                        db,
                        &i.task,
                        &c.channel_id,
                        text(args, "request_key")?,
                        &paths,
                    )
                },
            )
        })?;
        return Ok(ProjectStep::Reply(crate::native_sources::reply(value)));
    }
    let path = text(args, "path")?;
    safe(path)?;
    let root_path = if scoped {
        root
    } else {
        store.key().checkout_root()
    };
    store.write(|db| {
        authorize(db, i, c, None)?;
        writable_target(db, i, root_path, path, scoped)
    })?;
    let hash = digest(&serde_json::to_vec(&json!([name, args]))?);
    let key = args["request_key"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("file:{hash}"));
    let saved:Option<(String,String,String)>=store.read(|db|Ok(db.query_row("SELECT operation,digest,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
        (&i.task,&c.channel_id,&key),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?))?;
    if let Some((op, h, v)) = saved {
        if op != name || h != hash {
            return Err(CoreError::Refused("request_key_conflict"));
        }
        let v: Value = serde_json::from_str(&v)?;
        if binding.is_some() && v.get("checkout") != binding {
            return Err(CoreError::Refused("worktree_receipt_binding_mismatch"));
        }
        let v = if v["complete"] == true {
            v
        } else {
            reconcile_file(store, &i.task, &c.channel_id, &key, &v)?
                .ok_or(CoreError::Refused("file_outcome_unknown"))?
        };
        return Ok(ProjectStep::Reply(v["reply"].clone()));
    }
    let denied = store.write(|db| {
        authorize(db, i, c, None)?;
        writable_target(db, i, root_path, path, scoped)?;
        if let Some(code) = lifetime_refusal(wire) {
            let denial = lifetime_denial(code, binding);
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
                (
                    &i.task,
                    &key,
                    &c.channel_id,
                    name,
                    &hash,
                    denial.to_string(),
                ),
            )?;
            return Ok(Some(denial["reply"].clone()));
        }
        match WorkerLeaseFence::new(root_path, path, &[])?.check(db) {
            Ok(()) => Ok(None),
            Err(CoreError::OwnerFileLeaseHeld { .. }) => {
                let denial = lease_denial(binding);
                db.execute(
                    "INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
                    (
                        &i.task,
                        &key,
                        &c.channel_id,
                        name,
                        &hash,
                        denial.to_string(),
                    ),
                )?;
                Ok(Some(denial["reply"].clone()))
            }
            Err(error) => Err(error),
        }
    })?;
    if let Some(denied) = denied {
        return Ok(ProjectStep::Reply(denied));
    }
    let writes_entire_file = name == "project_write"
        || args["edits"]
            .as_array()
            .is_some_and(|edits| edits.iter().any(|edit| edit["replace_all"] == true));
    if writes_entire_file && scoped {
        if let Some(assignment) = &i.assignment {
            let shared = store.read(|db| {
                cortex_core::workspace::worktrees::assignments::shared_paths(
                    db, &i.task, assignment,
                )
            })?;
            if shared.iter().any(|shared| shared == path) {
                return Err(CoreError::Refused(
                    "assignment_shared_file_precise_edit_required",
                ));
            }
        }
    }
    let mut original = None;
    let old = match parent(root_path, path) {
        Ok((folder, file)) => read_project_entry(&folder, &file, true)?.map(|(bytes, mode, id)| {
            original = id;
            (bytes, mode)
        }),
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            if name != "project_write" {
                return Err(CoreError::Refused("file_missing"));
            }
            None
        }
        Err(e) => return Err(e),
    };
    let old_hash = old
        .as_ref()
        .map(|(b, _)| digest(b))
        .unwrap_or("absent".into());
    let covered = coverage(store, i, c, path, &old_hash, binding)?;
    if name == "project_write" {
        if text(args, "expected_sha256")? != old_hash {
            return Err(CoreError::Refused("gateway_write_conflict"));
        }
        if old.is_some() {
            require_read(
                read_state(store, i, c, path, binding)?.as_ref(),
                &old_hash,
                true,
            )?;
        }
    } else {
        if old.is_none() {
            return Err(CoreError::Refused("file_missing"));
        }
        // A peer may have changed another part of this file while this channel
        // yielded its scope. Even an unambiguous old_string then needs a fresh read.
        if store.read(|db| Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
             AND ((type='WORKER_WRITE_SCOPE_RECLAIMED' AND json_extract(payload_json,'$.channel_id')=?)
             OR (type='WORKER_QUESTION_WRITER_RETIRING' AND EXISTS (SELECT 1 FROM runtime_nodes n
                  WHERE n.task_id=runtime_events.task_id AND n.assignment_ref=?
                  AND n.revision=json_extract(payload_json,'$.revision')
                  AND n.node_id=json_extract(payload_json,'$.node_id')))))",
            (&i.task,&c.channel_id,&i.assignment), |r|r.get::<_,bool>(0))?))? {
            require_read(read_state(store, i, c, path, binding)?.as_ref(), &old_hash, false)?;
        }
        // Otherwise a missing or stale read does not block an edit: it applies when each
        // old_string still matches the current bytes as required; otherwise the
        // caller returns the current page as a read.
    }
    let encoding = args["encoding"].as_str().unwrap_or("utf8");
    if !matches!(encoding, "utf8" | "base64")
        || (name != "project_write" && args.get("encoding").is_some_and(|v| !v.is_null()))
    {
        *failed_field = Some("encoding".to_owned());
        return Err(CoreError::Refused("invalid_arguments"));
    }
    let binary_write = name == "project_write" && encoding == "base64";
    let previous_text: Option<String> = old
        .as_ref()
        .and_then(|(b, _)| std::str::from_utf8(b).ok())
        .filter(|t| !t.contains('\0'))
        .map(str::to_owned);
    if name == "project_edit" && old.is_some() && previous_text.is_none() {
        return Err(CoreError::Refused("binary_file"));
    }
    let previous = previous_text.clone().unwrap_or_default();
    let previous_len = old.as_ref().map_or(0, |(b, _)| b.len());
    let mut next_bytes: Vec<u8> = Vec::new();
    let mut next = if binary_write {
        use base64::Engine as _;
        let raw: String = text(args, "content")?
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        next_bytes = base64::engine::general_purpose::STANDARD
            .decode(raw.as_bytes())
            .map_err(|_| {
                *failed_field = Some("content".to_owned());
                CoreError::Refused("invalid_arguments")
            })?;
        if next_bytes.len() > 750_000 {
            *failed_field = Some("content".to_owned());
            return Err(CoreError::Refused("invalid_arguments"));
        }
        String::from_utf8(next_bytes.clone())
            .ok()
            .filter(|t| !t.contains('\0'))
            .unwrap_or_default()
    } else if name == "project_write" {
        text(args, "content")?.to_owned()
    } else {
        let mut next = previous.clone();
        for (index, edit) in args["edits"]
            .as_array()
            .ok_or(CoreError::Refused("invalid_edits"))?
            .iter()
            .enumerate()
        {
            let old = text(edit, "old_string")?;
            let new = text(edit, "new_string")?;
            if old.is_empty() {
                return Err(CoreError::Refused("invalid_edits"));
            }
            let count = next
                .char_indices()
                .filter(|(offset, _)| next[*offset..].starts_with(old))
                .count();
            if count == 0 {
                *failed_field = Some(format!("edits[{index}].old_string"));
                return Err(CoreError::Refused("gateway_edit_not_found"));
            }
            if old == new {
                // Already in the requested state: an idempotent success, not an error.
                continue;
            }
            if count > 1 && edit["replace_all"] != true {
                *failed_field = Some(format!("edits[{index}].old_string"));
                return Err(CoreError::Refused("gateway_edit_not_unique"));
            }
            next = if edit["replace_all"] == true {
                next.replace(old, new)
            } else {
                next.replacen(old, new, 1)
            };
        }
        next
    };
    if !binary_write && next.contains('\0') {
        return Err(CoreError::Refused("binary_file"));
    }
    if path == ".gitignore" {
        if binary_write && next_bytes.len() != next.len() {
            return Err(CoreError::Refused("binary_file"));
        }
        let rule = format!(
            "/{}/",
            store
                .key()
                .directory()
                .file_name()
                .unwrap()
                .to_string_lossy()
        );
        if !next.lines().any(|l| l == rule) {
            if !next.ends_with('\n') {
                next.push('\n');
            }
            next.push_str(&format!("{rule}\n"));
        }
    }
    if !binary_write {
        next_bytes = next.as_bytes().to_vec();
    } else if path == ".gitignore" {
        next_bytes = next.as_bytes().to_vec();
    }
    if name == "project_edit"
        && next_bytes == old.as_ref().map(|(b, _)| b.as_slice()).unwrap_or_default()
    {
        // Every edit was already applied: nothing to write, nothing to re-read.
        return Ok(ProjectStep::Reply(crate::native_sources::reply(
            json!({"path":path,"outcome":"unchanged","sha256":old_hash,"size_bytes":previous_len,"byte_count":previous_len,"edits_applied":0,"read_coverage_complete":covered["complete"] == true}),
        )));
    }
    let new_hash = digest(&next_bytes);
    let (added, removed) = line_delta(&previous, &next);
    let complete = path != ".gitignore"
        && (old.is_none() || covered["complete"] == true || name == "project_write");
    let diff = format!(
        "--- {path}\n+++ {path}\n@@ -1,{} +1,{} @@\n{}{}",
        previous.lines().count(),
        next.lines().count(),
        previous
            .lines()
            .map(|l| format!("-{l}\n"))
            .collect::<String>(),
        next.lines().map(|l| format!("+{l}\n")).collect::<String>()
    );
    let bounded = diff.chars().take(4000).collect::<String>();
    // Retain a bounded historical patch outside the model reply when the inline receipt cannot hold the change.
    let owner_patch = if !binary_write
        && (old.is_none() || previous_text.is_some())
        && bounded.len() < diff.len()
        && !(name == "project_edit"
            && path != ".gitignore"
            && crate::owner_edit_diff::retained_edit_input(store, i, &key, &hash))
    {
        crate::owner_edit_diff::save_patch(path, &previous, &next)
    } else {
        None
    };
    let v = crate::native_sources::reply(
        json!({"diff":bounded,"diff_truncated":bounded.len()<diff.len(),"path":path,"outcome":"written","encoding":encoding,"sha256":new_hash,"full_content_sha256":if complete{json!(new_hash)}else{Value::Null},
        "previous_size_bytes":previous_len,"size_bytes":next_bytes.len(),"byte_count":next_bytes.len(),"edits_applied":if name=="project_edit"{args["edits"].as_array().map(Vec::len)}else{None},"previous_lines":previous.lines().count(),"new_lines":next.lines().count(),
        "drastic_shrink":next_bytes.len()*2<previous_len,"read_coverage_complete":complete}),
    );
    // Bind both hashes and the acknowledgement before replacement. Recovery
    // observes bytes only; it never re-executes the edit or grants read coverage.
    let mut intent = json!({"complete":false,"path":path,"workspace":scoped.then_some(root_path),"before_sha256":old_hash,"after_sha256":new_hash,"reply":v});
    if let Some(patch) = &owner_patch {
        intent["ownerPatch"] = json!(patch);
    }
    if let Some(binding) = binding {
        intent["checkout"] = binding.clone();
    }
    store.write(|db| {
        authorize(db, i, c, None)?;
        writable_target(db, i, root_path, path, scoped)?;
        missing_parents(root_path, path, |parent| {
            writable_target(db, i, root_path, parent, scoped)
        })?;
        intent["revision"] = json!(lifecycle::domain::task_tx(db, &i.task)?.1);
        db.execute(
            "INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
            (
                &i.task,
                &key,
                &c.channel_id,
                name,
                &hash,
                intent.to_string(),
            ),
        )?;
        Ok(())
    })?;
    let plan = WritePlan {
        folder: None,
        root: root_path.to_owned(),
        path: path.to_owned(),
        scoped,
        authority: i.clone(),
        credential: c.clone(),
        wire: wire.cloned(),
        key,
        hash,
        operation: name.to_owned(),
        intent,
        original,
        mode: old.as_ref().map_or(0o644, |(_, m)| *m),
        bytes: next_bytes,
        complete,
        event: json!({"channel_id":c.channel_id,"path":path,"sha256":new_hash,"encoding":encoding,"add":added,"del":removed}),
        protected: admitted(path),
    };
    let folder = store.write(|db| {
        let missing = missing_parents(root_path, path, |parent| {
            writable_target(db, i, root_path, parent, scoped)
        })?;
        if let Some(reply) = plan.check(db, &missing)? {
            return Ok(Err(reply));
        }
        // Creating a missing parent is itself an authorized project mutation.
        Ok(Ok(parent_for_effect(root_path, path, &missing)?.0))
    })?;
    match folder {
        Ok(folder) => Ok(ProjectStep::Write(Box::new(WritePlan {
            folder: Some(folder),
            ..plan
        }))),
        Err(reply) => Ok(ProjectStep::Reply(reply)),
    }
}

pub(super) struct WritePlan {
    root: std::path::PathBuf,
    path: String,
    scoped: bool,
    authority: Identity,
    credential: Credential,
    wire: Option<cortex_engine::broker::CommandRequest>,
    key: String,
    hash: String,
    operation: String,
    intent: Value,
    original: Option<[u64; 8]>,
    mode: u32,
    bytes: Vec<u8>,
    complete: bool,
    event: Value,
    protected: bool,
    folder: Option<File>,
}

impl WritePlan {
    fn check(
        &self,
        db: &rusqlite::Transaction<'_>,
        missing: &[String],
    ) -> CoreResult<Option<Value>> {
        let (i, c) = (&self.authority, &self.credential);
        authorize(db, i, c, None)?;
        writable_target(db, i, &self.root, &self.path, self.scoped)?;
        if self.intent["revision"] != lifecycle::domain::task_tx(db, &i.task)?.1 {
            return Err(CoreError::Refused("stale_project_write"));
        }
        let pending: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=? AND operation=? AND digest=? AND result_json=?)",
            (&i.task, &c.channel_id, &self.key, &self.operation, &self.hash, self.intent.to_string()),
            |row| row.get(0),
        )?;
        if !pending {
            return Err(CoreError::Refused("file_intent_changed"));
        }
        let binding = self.intent.get("checkout");
        let denial = match WorkerLeaseFence::new(&self.root, &self.path, missing)?.check(db) {
            Ok(()) => {
                lifetime_refusal(self.wire.as_ref()).map(|code| lifetime_denial(code, binding))
            }
            Err(CoreError::OwnerFileLeaseHeld { .. }) => Some(lease_denial(binding)),
            Err(error) => return Err(error),
        };
        if let Some(denial) = denial {
            db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=?",
                (denial.to_string(), &i.task, &c.channel_id, &self.key))?;
            return Ok(Some(denial["reply"].clone()));
        }
        Ok(None)
    }

    pub(super) fn stage(mut self: Box<Self>) -> CoreResult<StagedWrite> {
        let folder = self.folder.take().expect("authorized parent");
        let name = format!(".cortex-edit-{}", &crate::native_effects::identity()?[..16]);
        let file = openat(
            &folder,
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        )?;
        let mut temp = Replacement {
            folder,
            name,
            file,
            published: false,
        };
        temp.file.write_all(&self.bytes)?;
        temp.file
            .set_permissions(fs::Permissions::from_mode(self.mode))?;
        temp.file.sync_all()?;
        let identity = file_identity(&temp.file.metadata()?);
        self.bytes = Vec::new();
        Ok(StagedWrite {
            plan: self,
            temp,
            identity,
        })
    }
}

struct Replacement {
    folder: File,
    name: String,
    file: File,
    published: bool,
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if let (Ok(own), Ok(current)) = (
            self.file.metadata(),
            openat(&self.folder, &self.name, libc::O_PATH).and_then(|f| Ok(f.metadata()?)),
        ) {
            if (own.dev(), own.ino()) == (current.dev(), current.ino()) {
                let name = std::ffi::CString::new(self.name.as_str()).unwrap();
                unsafe { libc::unlinkat(self.folder.as_raw_fd(), name.as_ptr(), 0) };
            }
        }
    }
}

pub(super) struct StagedWrite {
    plan: Box<WritePlan>,
    temp: Replacement,
    identity: [u64; 8],
}

impl StagedWrite {
    pub(super) fn publish(mut self, store: &Store) -> CoreResult<Value> {
        let plan = &mut self.plan;
        let temp = &mut self.temp;
        let _admitted = plan.protected.then(|| Admitted::enter(&plan.path));
        let (i, c) = (&plan.authority, &plan.credential);
        let binding = plan.intent.get("checkout");
        if binding.is_some() && checkout_binding(store, i)?.as_ref() != binding {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        let denied = store.write(|db| {
            let (folder, file) = parent(&plan.root, &plan.path)?;
            let pinned = temp.folder.metadata()?;
            let current = folder.metadata()?;
            if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
                return Err(CoreError::Refused("gateway_stale_read"));
            }
            if let Some(reply) = plan.check(db, &[])? {
                return Ok(Some(reply));
            }
            // The initial hash covered a stable descriptor. Compare both entries
            // against their exact snapshots without reading either body here.
            let observed = match openat(&folder, &file, libc::O_PATH) {
                Ok(entry) => Some(file_identity(&entry.metadata()?)),
                Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            if observed != plan.original
                || file_identity(&openat(&folder, &temp.name, libc::O_PATH)?.metadata()?)
                    != self.identity
            {
                return Err(CoreError::Refused("gateway_stale_read"));
            }
            let src = std::ffi::CString::new(temp.name.as_str()).unwrap();
            let dest = std::ffi::CString::new(file).unwrap();
            let flags = if plan.original.is_none() {
                libc::RENAME_NOREPLACE
            } else {
                0
            };
            let rc = unsafe {
                libc::renameat2(
                    folder.as_raw_fd(),
                    src.as_ptr(),
                    folder.as_raw_fd(),
                    dest.as_ptr(),
                    flags,
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            temp.published = true;
            Ok(None)
        })?;
        if let Some(denied) = denied {
            return Ok(denied);
        }
        temp.folder.sync_all()?;
        save_coverage(
            store,
            i,
            c,
            &plan.path,
            &json!({"sha256":plan.intent["after_sha256"],"complete":plan.complete,"lines":[]}),
            binding,
        )?;
        let mut settled = json!({"complete":true,"reply":plan.intent["reply"],"revision":plan.intent["revision"]});
        if let Some(patch) = plan.intent.get("ownerPatch") {
            settled["ownerPatch"] = patch.clone();
        }
        plan.event["operation"] = json!(plan.operation);
        plan.event["revision"] = plan.intent["revision"].clone();
        plan.event["request_key"] = json!(plan.key);
        if let Some(binding) = binding {
            settled["checkout"] = binding.clone();
            plan.event["checkout"] = binding.clone();
        }
        store.write(|db| {
            let count = db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=? AND result_json=?",
                (settled.to_string(),&i.task,&c.channel_id,&plan.key,plan.intent.to_string()))?;
            if count != 1 { return Err(CoreError::Refused("file_intent_changed")); }
            lifecycle::event_tx(db,&i.task,"NATIVE_PROJECT_WRITTEN",plan.event.take())?;
            Ok(())
        })?;
        Ok(settled["reply"].take())
    }
}
/// Lines added and removed by one write: the common leading and trailing lines
/// are unchanged, the lines between them are replaced. Exact for one contiguous
/// edit and an upper bound for several separated ones.
fn line_delta(previous: &str, next: &str) -> (usize, usize) {
    let (a, b): (Vec<&str>, Vec<&str>) = (previous.lines().collect(), next.lines().collect());
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    (b.len() - head - tail, a.len() - head - tail)
}
#[cfg(test)]
mod line_delta_tests {
    use super::line_delta;
    #[test]
    fn counts_appended_replaced_and_removed_lines() {
        assert_eq!(line_delta("", "one\n"), (1, 0));
        assert_eq!(line_delta("one\n", "one\nThank you!\n"), (1, 0));
        assert_eq!(line_delta("a\nb\nc\n", "a\nX\nc\n"), (1, 1));
        assert_eq!(line_delta("a\nb\n", "a\n"), (0, 1));
        assert_eq!(line_delta("same\n", "same\n"), (0, 0));
    }
}

// Diff hints are optional. Never use a partial diff, or wait indefinitely
// for a Git helper holding the pipe open. Share the deadline across a packet.
struct ReviewGit {
    deadline: std::time::Instant,
    remaining: usize,
}

impl ReviewGit {
    fn new() -> Self {
        Self {
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
            remaining: 8 << 20,
        }
    }

    fn run(&mut self, root: &Path, args: &[&str]) -> Option<Vec<u8>> {
        use std::{os::unix::process::CommandExt, process::Stdio, time::Instant};
        if self.remaining == 0 || Instant::now() >= self.deadline {
            return None;
        }
        let mut child = std::process::Command::new("/usr/bin/git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .ok()?;
        let result = (|| {
            let mut pipe = child.stdout.take()?;
            if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                return None;
            }
            let mut data = Vec::new();
            let mut buf = [0; 65536];
            while Instant::now() < self.deadline {
                match pipe.read(&mut buf) {
                    Ok(0) => {
                        if let Some(status) = child.try_wait().ok()? {
                            return Some((status, data));
                        }
                    }
                    Ok(n) => {
                        self.remaining = self.remaining.saturating_sub(n);
                        if self.remaining == 0 {
                            return None;
                        }
                        data.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => return None,
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            None
        })();
        if result.is_none() {
            // The leader has not been reaped. This group is private to the command.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
        }
        let (status, data) = result?;
        status.success().then_some(data)
    }
}

/// Lines of a modified, Git-tracked file a reviewer must read: every line of the
/// current file that differs from `base` (the commit checked out when the task's
/// execution started), with three lines of context, as inclusive 1-based
/// `[start, end]` ranges. That difference includes all of the task's changes, also
/// any committed since, and any uncommitted change that predates the task, so it
/// never covers less than the task changed. `None` (the whole file stays required)
/// for a file absent from `base`, a Git failure, or ranges not smaller than the file.
fn review_line_ranges(
    git: &mut ReviewGit,
    root: &Path,
    base: &str,
    path: &str,
    current: &[u8],
) -> Option<Vec<[u64; 2]>> {
    if base.len() != 40 || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    const CONTEXT: u64 = 3;
    let literal = format!(":(literal){path}");
    git.run(root, &["cat-file", "-e", &format!("{base}:{path}")])?;
    let out = git.run(
        root,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=0",
            base,
            "--",
            &literal,
        ],
    )?;
    let text = String::from_utf8(out).ok()?;
    // Count lines exactly as project_read does (`split_inclusive`): a final line
    // break ends the last line and starts no further one, so a range never names a
    // line past `total_lines` that no read could cover.
    let total = current.split_inclusive(|b| *b == b'\n').count() as u64;
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    for line in text.lines().filter(|l| l.starts_with("@@ ")) {
        // @@ -a[,b] +c[,d] @@
        let new = line.split(' ').nth(2)?.strip_prefix('+')?;
        let (start, count) = match new.split_once(',') {
            Some((s, n)) => (s.parse::<u64>().ok()?, n.parse::<u64>().ok()?),
            None => (new.parse::<u64>().ok()?, 1),
        };
        // A pure deletion (count 0) sits after line `start`: read around it.
        let (first, last) = if count == 0 {
            (start, start.checked_add(1)?)
        } else {
            (start, start.checked_add(count - 1)?)
        };
        if start > total || (count != 0 && last > total) {
            return None;
        }
        let range = [
            first.saturating_sub(CONTEXT).max(1),
            (last + CONTEXT).min(total.max(1)),
        ];
        match ranges.last_mut() {
            Some(prev) if range[0] <= prev[1] + 1 => prev[1] = prev[1].max(range[1]),
            _ => ranges.push(range),
        }
    }
    let required: u64 = ranges.iter().map(|[a, b]| b + 1 - a).sum();
    (!ranges.is_empty() && required < total).then_some(ranges)
}
/// Bytes of a changed file a reviewer cannot review as text: `image`, `binary` (not
/// UTF-8, or containing NUL) or `opaque` (encoded or minified text: at least 8 KiB
/// with lines averaging over 1,000 bytes, or base64-like lines without spaces).
/// `None` for ordinary text, which a review must read.
pub(crate) fn review_text(b: &[u8]) -> Option<&'static str> {
    if mime(b).is_some() {
        return Some("image");
    }
    let Ok(text) = std::str::from_utf8(b) else {
        return Some("binary");
    };
    if text.contains('\0') {
        return Some("binary");
    }
    // An SVG is a picture: its markup is drawing data, not reviewable prose or code.
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if (head.starts_with("<svg") || head.starts_with("<?xml") || head.starts_with("<!--"))
        && text[..text.floor_char_boundary(4096)].contains("<svg")
    {
        return Some("image");
    }
    if b.len() < 8192 {
        return None;
    }
    let lines = text.split_inclusive('\n').count().max(1);
    if b.len() / lines > 1000 {
        return Some("opaque");
    }
    // Base64/base64url text: every non-empty line uses only that alphabet, and
    // nearly all of them are long (wrapped encoded data, not words or code).
    let (mut count, mut long) = (0usize, 0usize);
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if !line
            .trim_end_matches('\r')
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+/=-_".contains(&c))
        {
            return None;
        }
        count += 1;
        long += usize::from(line.len() >= 40);
    }
    (long * 10 >= count * 9).then_some("opaque")
}
/// Text a review is not required to read completely: more than about eight
/// `project_read` pages (8,000 bytes each) of required bytes. Large generated
/// data (a 66 KiB page snapshot, twenty pages) had turned every review of a task
/// into coverage refusals (owner store 2026-11-21); such a file is a disclosed
/// limit (`review_content: "bulk"`) unless the review reads it completely.
const BULK_BYTES: usize = 64 * 1024;
/// Count only the exact, sorted, disjoint obligations from `review_line_ranges`.
/// Optionally bridge small gaps for reading. Limit the cumulative extra lines
/// per merged window and leave room for numbering and JSON in a batch item.
/// A long individual range still uses normal project_read pagination.
fn review_read_windows(bytes: &[u8], ranges: &[[u64; 2]]) -> (usize, Vec<[u64; 2]>) {
    let mut lines = bytes.split_inclusive(|b| *b == b'\n').map(<[u8]>::len);
    let mut take_bytes = |count: u64| lines.by_ref().take(count as usize).sum::<usize>();
    let mut windows: Vec<[u64; 2]> = Vec::new();
    let mut required = 0;
    let mut extra = 0;
    let mut window_bytes = 0;
    let mut previous_end = 0;
    for &[start, end] in ranges {
        let gap = start - previous_end - 1;
        let gap_bytes = take_bytes(gap);
        let range_bytes = take_bytes(end - start + 1);
        previous_end = end;
        required += range_bytes;
        if let Some([first, last]) = windows.last_mut() {
            let merged_bytes = window_bytes + gap_bytes + range_bytes;
            if extra + gap <= 24 && end - *first < 128 && merged_bytes <= 4096 {
                extra += gap;
                window_bytes = merged_bytes;
                *last = end;
                continue;
            }
        }
        windows.push([start, end]);
        window_bytes = range_bytes;
        extra = 0;
    }
    (required, windows)
}
/// Adds `review_lines` to each modified, tracked file of a review packet whose
/// changed lines are fewer than the whole file (`review_line_ranges`), and drops a
/// stale one. Called whenever the packet names the files' current bytes.
/// `base` is the `head` of the packet's `change_boundary.baseline_event`; without
/// one (no commit yet, or it is unknown) every file stays a complete read.
///
/// It also marks a changed file whose current bytes (exactly those of its
/// `current_sha256`) have no reviewable text with `review_content` (`review_text`):
/// such a file is never a missing review read; an approval records it as an
/// `unverified` limit (`completion::review_change_set_limits_tx`) unless the review
/// read it completely (an image directly, so that it was shown). Text whose required
/// bytes (the `review_lines` ranges, or the whole file) exceed `BULK_BYTES` is
/// marked `bulk` the same way.
#[cfg(test)]
pub(crate) fn add_review_lines(
    root: &Path,
    base: Option<&str>,
    packet: &mut Value,
) -> Option<usize> {
    review_lines(root, base, packet, ReviewMode::BestEffort)
        .ok()
        .flatten()
}

/// Prepare line ranges only when every advertised content hash still matches.
pub(super) fn prepare_review_lines(
    root: &Path,
    base: Option<&str>,
    packet: &mut Value,
) -> Result<Option<usize>, ()> {
    review_lines(root, base, packet, ReviewMode::Verify)
}

pub(super) fn rebound_review_lines(
    root: &Path,
    base: Option<&str>,
    packet: &mut Value,
) -> Result<Option<usize>, ()> {
    lifecycle::completion::apply_review_read_policy(packet);
    review_lines(root, base, packet, ReviewMode::Refresh)
}

#[derive(PartialEq)]
enum ReviewMode {
    #[cfg(test)]
    BestEffort,
    Verify,
    Refresh,
}

// Compare the named entry without following a substituted ancestor or a
// mount alias. A leaf symlink has its own identity, even when dangling.
pub(super) fn review_identity(folder: &File, path: &str) -> CoreResult<Option<[u64; 8]>> {
    match openat(folder, path, libc::O_PATH | libc::O_NOFOLLOW) {
        Ok(file) => Ok(Some(file_identity(&file.metadata()?))),
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CoreError::Refused("review_revision_unavailable")),
    }
}

struct ReviewBytes {
    hash: String,
    buffered: Option<Vec<u8>>,
}

// Keep the same per-file and total byte limits as native_effects' project
// observation. Very large files still need a hash, but not a full allocation.
fn review_bytes(root: &Path, path: &str, budget: &mut u64) -> Result<Option<ReviewBytes>, ()> {
    let pinned = match parent(root, path).and_then(|(dir, name)| openat(&dir, &name, libc::O_PATH))
    {
        Ok(file) => file,
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(CoreError::Refused("symlink_refused")) => return Ok(None),
        Err(_) => return Err(()),
    };
    let before = pinned.metadata().map_err(|_| ())?;
    if !before.is_file() {
        return Ok(None);
    }
    if before.len() > *budget || before.len() > 4_u64 << 30 {
        return Err(());
    }
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd())).map_err(|_| ())?;
    let bytes = read_review_bytes(&file, before.len(), budget, 256 << 20)?;
    if file_identity(&before) != file_identity(&file.metadata().map_err(|_| ())?) {
        return Err(());
    }
    Ok(Some(bytes))
}

fn read_review_bytes(
    file: impl Read,
    size: u64,
    budget: &mut u64,
    buffer_limit: u64,
) -> Result<ReviewBytes, ()> {
    let mut reader = file.take(size + 1);
    let mut hash = Sha256::new();
    let mut buffered = (size <= buffer_limit).then(Vec::new);
    let mut chunk = [0; 65536];
    let mut total = 0;
    loop {
        let n = reader.read(&mut chunk).map_err(|_| ())?;
        if n == 0 {
            break;
        }
        *budget = budget.saturating_sub(n as u64);
        total += n as u64;
        hash.update(&chunk[..n]);
        if let Some(bytes) = &mut buffered {
            bytes.extend_from_slice(&chunk[..n]);
        }
    }
    if total != size {
        return Err(());
    }
    Ok(ReviewBytes {
        hash: format!("{:x}", hash.finalize()),
        buffered,
    })
}

#[cfg(test)]
#[test]
fn large_review_files_stream_the_exact_hash_and_charge_failed_reads() {
    let mut budget = 32;
    let data = b"review bytes";
    let observed = read_review_bytes(&data[..], data.len() as u64, &mut budget, 2).unwrap();
    assert!(observed.buffered.is_none());
    assert_eq!(observed.hash, digest(data));
    assert_eq!(budget, 20);
    assert!(read_review_bytes(&data[..], 5, &mut budget, 2).is_err());
    assert_eq!(budget, 14);
}

fn review_lines(
    root: &Path,
    base: Option<&str>,
    packet: &mut Value,
    mode: ReviewMode,
) -> Result<Option<usize>, ()> {
    let mut observed = Some(0usize);
    if packet["changed_files"]["required"].as_u64().unwrap_or(0) == 0
        || packet["changed_files"]["more"]["required"]
            .as_u64()
            .unwrap_or(0)
            > 0
    {
        observed = None;
    }
    let Some(files) = packet["changed_files"]["files"].as_array_mut() else {
        return Ok(None);
    };
    let mut any = false;
    let mut bulk = false;
    let mut hint_budget = 4096usize;
    let mut budget = 8_u64 << 30;
    let mut git = ReviewGit::new();
    for file in files {
        let task_file = file["required"] == true;
        if let Some(entry) = file.as_object_mut() {
            entry.remove("review_lines");
            entry.remove("read_windows");
            entry.remove("review_content");
        }
        let Some(path) = file["path"].as_str().map(str::to_owned) else {
            continue;
        };
        let refreshed = if mode == ReviewMode::Refresh && file["change"] != "deleted" {
            let current = review_bytes(root, &path, &mut budget)?;
            file["current_sha256"] = json!(current.as_ref().map(|bytes| &bytes.hash));
            current
        } else {
            None
        };
        let Some(hash) = file["current_sha256"].as_str().map(str::to_owned) else {
            if task_file {
                observed = None;
            }
            continue;
        };
        // Never ask a reviewer to read credential bytes. A `.env` (or other
        // credential file recognized by the gateway policy) is covered only by
        // the explicit `project_read(metadata_only: true)` receipt.
        if crate::native_engine_policy::credential_file(&path) && !review_template(&path) {
            if task_file {
                observed = None;
            }
            file["review_content"] = json!("sensitive_properties");
            continue;
        }
        let current = refreshed.or_else(|| {
            review_bytes(root, &path, &mut budget)
                .ok()
                .flatten()
                .filter(|b| b.hash == hash)
        });
        let Some(current) = current else {
            if matches!(mode, ReviewMode::Verify | ReviewMode::Refresh) {
                return Err(());
            }
            if task_file {
                observed = None;
            }
            continue;
        };
        let Some(current) = current.buffered else {
            if task_file {
                observed = None;
            }
            file["review_content"] = json!("bulk");
            bulk = true;
            continue;
        };
        if let Some(kind) = review_text(&current) {
            if task_file {
                observed = None;
            }
            file["review_content"] = json!(kind);
            continue;
        }
        let ranges = (file["change"] == "modified")
            .then(|| {
                base.and_then(|base| review_line_ranges(&mut git, root, base, &path, &current))
            })
            .flatten();
        // What the review would have to read: the changed ranges, or the whole file.
        let (required, windows) = match &ranges {
            Some(ranges) => review_read_windows(&current, ranges),
            None => (current.len(), Vec::new()),
        };
        if task_file {
            observed = observed.map(|bytes| bytes.saturating_add(required));
        }
        if required > BULK_BYTES {
            file["review_content"] = json!("bulk");
            bulk = true;
            continue;
        }
        if let Some(ranges) = ranges {
            if task_file && windows.len() < ranges.len() && windows.len() <= hint_budget / 6 {
                let hints = json!(windows);
                let size = r#","read_windows":"#.len() + hints.to_string().len();
                if size <= hint_budget {
                    hint_budget -= size;
                    file["read_windows"] = hints;
                }
            }
            file["review_lines"] = json!(ranges);
            any = true;
        }
    }
    if any {
        packet["changed_files"]["review_lines_guidance"] = json!("For outstanding reads, prefer read_windows when present to cover nearby changes together. Group independent project_read calls within the advertised read_batch bounds. For each inclusive [start,end], begin at start and limit each page to the smaller of the remaining lines and the advertised page maximum. Follow next_offset and next_column through the last segment of end. Only review_lines require coverage at the current bytes, including their context. Without review_lines read the whole required text file.");
    }
    let has_sensitive = packet["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|file| file["review_content"] == "sensitive_properties");
    if let Some(changed) = packet["changed_files"].as_object_mut() {
        if !any {
            changed.remove("review_lines_guidance");
        }
        changed.remove("review_content_guidance");
        let mut guidance = Vec::new();
        if has_sensitive {
            guidance.push("Read files named exactly .env.example as ordinary text. For sensitive_properties files such as .env, values are withheld. Use project_read with metadata_only: true (and optional property_names) to record a hash-bound property-only receipt. It returns property names and presence only, never values. If the required properties cannot be checked, keep the limitation unverified.");
        }
        if bulk {
            guidance.push("A file with review_content bulk is not required reading. Read what you need of it. Unless you read it completely, an approval discloses it as not reviewed in full.");
        }
        if !guidance.is_empty() {
            changed.insert("review_content_guidance".into(), json!(guidance.join(" ")));
        }
    }
    Ok(observed)
}
/// The commit checked out when the task's execution started: the `head` of the
/// execution baseline a review packet's change boundary names.
pub(crate) fn review_base(
    db: &rusqlite::Connection,
    task: &str,
    packet: &Value,
) -> CoreResult<Option<String>> {
    use rusqlite::OptionalExtension;
    let Some(event) = packet["change_boundary"]["baseline_event"].as_i64() else {
        return Ok(None);
    };
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.head') FROM runtime_events
             WHERE id=? AND task_id=? AND type='EXECUTION_BASELINE'",
            (event, task),
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

#[cfg(test)]
mod svg_content_tests {
    use super::review_text;

    #[test]
    fn review_text_handles_multibyte_xml_at_the_scan_boundary() {
        let text = format!("<?xml{}é", " ".repeat(4090));
        assert_eq!(review_text(text.as_bytes()), None);
    }

    /// Owner store 2026-11-21: a review was refused five times for 32 small
    /// generated SVG character parts. An SVG is a picture, never required text.
    #[test]
    fn an_svg_is_an_image_and_ordinary_markup_is_text() {
        for svg in [
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"2\"/></svg>",
            "<?xml version=\"1.0\"?>\n<svg viewBox=\"0 0 4 4\"></svg>\n",
            "\u{feff}<!-- generated -->\n<svg></svg>",
        ] {
            assert_eq!(review_text(svg.as_bytes()), Some("image"), "{svg}");
        }
        for text in [
            "<html><body><svg></svg></body></html>",
            "fn main() {}\n",
            "<?xml version=\"1.0\"?><project/>",
        ] {
            assert_eq!(review_text(text.as_bytes()), None, "{text}");
        }
    }
}

#[cfg(test)]
mod bulk_content_tests {
    use super::{add_review_lines, digest, review_read_windows, BULK_BYTES};
    use serde_json::json;

    /// AI-Frontier 2026-11-21: ~66 KiB generated Playwright page snapshots (about
    /// twenty pages) were required reads in every review. Text past about eight pages
    /// is `bulk`, a disclosed limit; ordinary text stays a required read.
    #[test]
    fn text_past_about_eight_pages_is_bulk_and_ordinary_text_is_required() {
        let root = std::env::temp_dir().join(format!("bulk-content-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let big: String = (0..2000)
            .map(|i| format!("- generic [ref=e{i}]: Page snapshot line\n"))
            .collect();
        assert!(big.len() > BULK_BYTES);
        let small = "fn main() {}\n";
        std::fs::write(root.join("page.yml"), &big).unwrap();
        std::fs::write(root.join("main.rs"), small).unwrap();
        let mut packet = json!({"changed_files":{"files":[
            {"path":"page.yml","change":"added","current_sha256":digest(big.as_bytes())},
            {"path":"main.rs","change":"added","current_sha256":digest(small.as_bytes())},
            {"path":".env","change":"added","current_sha256":digest(b"")},
        ]}});
        let _ = add_review_lines(&root, None, &mut packet);
        let files = &packet["changed_files"]["files"];
        assert_eq!(files[0]["review_content"], "bulk");
        assert!(files[1]["review_content"].is_null());
        assert_eq!(files[2]["review_content"], "sensitive_properties");
        assert!(packet["changed_files"]["review_content_guidance"]
            .as_str()
            .unwrap()
            .contains("metadata_only: true"));
        assert!(packet["changed_files"]["review_content_guidance"]
            .as_str()
            .unwrap()
            .contains("not required reading"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn required_bytes_count_only_the_ranges() {
        let text = b"a\nbb\nccc\ndddd\n";
        assert_eq!(review_read_windows(text, &[[2, 3]]).0, 7);
        assert_eq!(review_read_windows(text, &[[1, 1], [4, 9]]).0, 7);
    }

    #[test]
    fn review_read_windows_bound_context_and_preserve_required_bytes() {
        let lines = "x\n".repeat(2000);
        let ranges: Vec<_> = (0..193).map(|i| [10 * i + 1, 10 * i + 7]).collect();
        let (required, windows) = review_read_windows(lines.as_bytes(), &ranges);
        assert_eq!(required, 193 * 7 * 2);
        assert_eq!(windows.len(), 22);
        assert_eq!(windows[0], [1, 87]);
        assert!(ranges
            .iter()
            .all(|[a, b]| windows.iter().any(|[x, y]| x <= a && b <= y)));

        let far = [[1, 1], [27, 27], [28, 155]];
        assert_eq!(review_read_windows(lines.as_bytes(), &far).1, far);
        let long_gap = format!("a\n{}\nb", "x".repeat(4096));
        let narrow = [[1, 1], [3, 3]];
        let (required, windows) = review_read_windows(long_gap.as_bytes(), &narrow);
        assert_eq!(required, 3);
        assert_eq!(windows, narrow);
    }
}

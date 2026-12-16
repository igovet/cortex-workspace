//! An owner command can commit while a different task holds the projection.
//! The private, synced file is the receipt until its ordinary domain write
//! succeeds. Only the scheduler owner admits and retires commands. Readers
//! pin pending drafts across their SQL snapshot, including the handover.
use super::{
    journal,
    locks::{self, AccessLock},
    Store,
};
use crate::{
    error::refuse,
    ownership::OwnerEpoch,
    workspace::{self, control},
    CoreError, CoreResult,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    cell::RefCell,
    fs::{self, OpenOptions},
    io::{BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

mod draft_display;
#[cfg(test)]
mod recovery_tests;
pub use draft_display::DraftDisplay;
pub(crate) use draft_display::{CARD_BYTES, PREVIEW_BYTES};

const DIR: &str = "owner-commands";
const PIN: &str = ".readers";
const INVALID: CoreError = CoreError::Refused("invalid_owner_command");
const MAX: u64 = 64 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    checkout: PathBuf,
    project: String,
    actor: String,
    request: Value,
    receipt: Value,
    order: u64,
    task: String,
    owner: Option<(String, i64)>,
}

impl Command {
    fn path(&self, dir: &Path) -> CoreResult<PathBuf> {
        path(
            dir,
            &self.project,
            &self.actor,
            &self.request,
            self.owner.is_some(),
        )
    }
    fn created_at(&self) -> CoreResult<&str> {
        self.receipt["recordedAt"].as_str().ok_or(INVALID)
    }
    fn save(&self, store: &Store) -> CoreResult<()> {
        let dir = store.key().directory().join(DIR);
        locks::private_directory(&dir, false)?;
        let dest = self.path(&dir)?;
        let data = serde_json::to_vec(self)?;
        if data.len() as u64 > MAX {
            return refuse("owner_command_too_large");
        }
        let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        let result = (|| -> CoreResult<()> {
            let digest = crate::digest(&data);
            if self.owner.is_none() {
                draft_display::write(&mut file, self, data.len() as u64, &digest)?;
            }
            writeln!(file, "{digest}")?;
            file.write_all(&data)?;
            file.sync_all()?;
            // Requests with the same identity share an executor lane. Never
            // replace a previously committed claim, even on a lost response.
            if dest.try_exists()? {
                return refuse("owner_command_conflict");
            }
            super::migration::rename_new(&tmp, &dest)?;
            PUBLISHED.set(true);
            locks::sync_directory(&dir)?;
            store.key.notify_committed();
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
    fn materialize(&self, store: &Store) -> CoreResult<()> {
        if let Some((owner, epoch)) = &self.owner {
            control::materialize_active_prompt(
                store,
                &self.project,
                &self.actor,
                &self.request,
                &self.receipt,
                &self.task,
                &OwnerEpoch {
                    owner: owner.clone(),
                    epoch: *epoch,
                },
            )
        } else {
            if store.commit_file_draft(
                &self.project,
                &self.actor,
                &self.request,
                &self.receipt,
                &self.task,
            )? {
                return Ok(());
            }
            let reply = workspace::materialize_owner_draft(
                store,
                &self.project,
                &self.actor,
                &self.request,
                &self.task,
                self.created_at()?,
            )?;
            if self.receipt != reply.receipt {
                return refuse("owner_command_receipt_mismatch");
            }
            Ok(())
        }
    }
}

fn path(
    dir: &Path,
    project: &str,
    actor: &str,
    request: &Value,
    prompt: bool,
) -> CoreResult<PathBuf> {
    let id = request["requestId"].as_str().ok_or(INVALID)?;
    let scope = if prompt {
        Some(request["executionId"].as_str().ok_or(INVALID)?)
    } else {
        None
    };
    request_path(dir, project, actor, id, scope)
}

fn request_path(
    dir: &Path,
    project: &str,
    actor: &str,
    id: &str,
    scope: Option<&str>,
) -> CoreResult<PathBuf> {
    let hash = crate::digest(&serde_json::to_vec(&(project, actor, scope, id))?);
    Ok(dir.join(format!(
        "{}-{hash}.json",
        if scope.is_some() { "prompt" } else { "draft" }
    )))
}

fn load(file: &Path) -> CoreResult<Command> {
    let mut bytes = Vec::new();
    let mut reader = BufReader::new(locks::open_private(file, false, true)?);
    let display = draft_display::read(&mut reader, file)?;
    reader.take(MAX + 66).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX + 65
        || bytes.get(64) != Some(&b'\n')
        || bytes[..64] != *crate::digest(&bytes[65..]).as_bytes()
    {
        return Err(INVALID);
    }
    let command: Command = serde_json::from_slice(&bytes[65..])?;
    let expected = command.path(file.parent().ok_or(INVALID)?)?;
    if (expected != file && !(command.owner.is_some() && quarantined(&expected)? == file))
        || command.receipt["outcome"] != "recorded"
    {
        return Err(INVALID);
    }
    if let Some(display) = display {
        if DraftDisplay::from_command(&command)? != display {
            return Err(INVALID);
        }
    }
    Ok(command)
}
fn quarantined(file: &Path) -> CoreResult<PathBuf> {
    Ok(file.with_file_name(format!(
        "stale-{}",
        file.file_name().and_then(|n| n.to_str()).ok_or(INVALID)?
    )))
}

fn prior(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
    prompt: bool,
) -> CoreResult<Option<Command>> {
    let dir = store.key().directory().join(DIR);
    if !dir.try_exists()? {
        return Ok(None);
    }
    locks::private_directory(&dir, false)?;
    let file = path(&dir, project, actor, request, prompt)?;
    if prompt {
        let stale = quarantined(&file)?;
        if stale.try_exists()? {
            let cmd = load(&stale)?;
            if cmd.checkout != store.key().checkout_root() {
                return refuse("unauthorized");
            }
            return refuse(if cmd.request == *request {
                "stale_owner_prompt"
            } else {
                "payload_conflict"
            });
        }
    }
    if !file.try_exists()? {
        return Ok(None);
    }
    let command = load(&file)?;
    if command.checkout != store.key().checkout_root() {
        return refuse("unauthorized");
    }
    // A previous attempt may have lost its reply after rename but before
    // syncing the parent. Complete that fence before returning its receipt.
    locks::sync_directory(&dir)?;
    Ok(Some(command))
}

pub fn pending_prompt(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
) -> CoreResult<Option<Value>> {
    let Some(command) = prior(store, project, actor, request, true)? else {
        return Ok(None);
    };
    if command.request != *request {
        return refuse("payload_conflict");
    }
    Ok(Some(command.receipt))
}

thread_local! {
    static CLAIM:RefCell<Option<(PathBuf,Option<String>,u64)>>=const{RefCell::new(None)};
    static PUBLISHED:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
}
pub(super) fn claimed<T>(
    store: &Store,
    task: Option<String>,
    order: u64,
    body: impl FnOnce(&Store) -> CoreResult<T>,
    on_publish: impl FnOnce(),
) -> CoreResult<T> {
    struct Reset<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Reset<F> {
        fn drop(&mut self) {
            CLAIM.take();
            if PUBLISHED.replace(false) {
                self.0.take().unwrap()();
            }
        }
    }
    CLAIM.set(Some((store.key().directory(), task, order)));
    let _reset = Reset(Some(on_publish));
    body(store)
}
fn claim(store: &Store, task: Option<&str>) -> CoreResult<u64> {
    CLAIM.with_borrow(|slot| match slot {
        Some((root, expected, order))
            if root == &store.key().directory() && expected.as_deref() == task =>
        {
            Ok(*order)
        }
        _ => refuse("owner_command_unclaimed"),
    })
}
pub fn admit_prompt(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
) -> CoreResult<Option<(control::Binding, Value)>> {
    if !store.read_lane {
        return control::record_active_prompt(store, project, actor, request);
    }
    let Some((b, receipt)) = control::prepare_active_prompt(store, project, actor, request)? else {
        return Ok(None);
    };
    let order = claim(store, Some(&b.task))?;
    if let Some(old) = pending_prompt(store, project, actor, request)? {
        return Ok(Some((b, old)));
    }
    if receipt["outcome"] != "recorded" {
        return Err(INVALID);
    }
    Command {
        checkout: store.key().checkout_root().into(),
        project: project.into(),
        actor: actor.into(),
        request: request.clone(),
        receipt: receipt.clone(),
        order,
        task: b.task.clone(),
        owner: Some((b.owner.owner.clone(), b.owner.epoch)),
    }
    .save(store)?;
    Ok(Some((b, receipt)))
}

pub(super) fn draft(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
    registered: impl FnOnce(&str),
) -> CoreResult<Value> {
    if !store.read_lane && CLAIM.with_borrow(Option::is_none) {
        return Ok(workspace::create_draft(store, project, actor, request)?.receipt);
    }
    let order = claim(store, None)?;
    let task = format!("wt_{}", uuid::Uuid::new_v4().simple());
    let reply = workspace::prepare_owner_draft(store, project, actor, request, &task)?;
    if !reply.fresh {
        return Ok(reply.receipt);
    }
    if let Some(old) = prior(store, project, actor, request, false)? {
        return Ok(if old.request == *request {
            old.receipt
        } else {
            workspace::owner_draft_conflict(request, &old.receipt)
        });
    }
    if reply.receipt["outcome"] == "recorded" {
        let command = Command {
            checkout: store.key().checkout_root().into(),
            project: project.into(),
            actor: actor.into(),
            request: request.clone(),
            receipt: reply.receipt.clone(),
            order,
            task,
            owner: None,
        };
        registered(&command.task);
        command.save(store)?;
    }
    Ok(reply.receipt)
}

/// Acquire before beginning the board snapshot. Publication only needs an
/// exclusive pin for retiring a file, after its SQL transaction has committed.
pub fn pin(store: &Store) -> CoreResult<Option<AccessLock>> {
    pin_at(&store.key().directory().join(DIR))
}

/// Collect display headers before acquiring the committed board snapshot.
pub(crate) fn draft_headers(
    root: &Path,
    project: &str,
    actor: &str,
    checkout: &Path,
) -> CoreResult<Vec<DraftDisplay>> {
    let dir = root.join(DIR);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    locks::private_directory(&dir, false)?;
    let mut ids = std::collections::BTreeSet::new();
    let mut rows = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let file = entry?;
        if !file.file_name().as_encoded_bytes().starts_with(b"draft-") {
            continue;
        }
        let draft = draft_display::open(&file.path())?;
        if draft.project != project || draft.actor != actor {
            continue;
        }
        if draft.checkout != checkout {
            return refuse("unauthorized");
        }
        if !ids.insert(draft.id.clone()) {
            return Err(INVALID);
        }
        rows.push(draft);
    }
    rows.sort_unstable_by_key(|draft| draft.order);
    Ok(rows)
}

pub(crate) fn validate_draft_receipt(draft: &DraftDisplay, receipt: &str) -> CoreResult<()> {
    let receipt: Value = serde_json::from_str(receipt)?;
    if receipt["target"] != draft.id
        || receipt["recordedAt"] != draft.created_at
        || receipt["outcome"] != "recorded"
    {
        return Err(INVALID);
    }
    Ok(())
}

fn pin_at(dir: &Path) -> CoreResult<Option<AccessLock>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    locks::private_directory(dir, false)?;
    Ok(Some(AccessLock::acquire(
        &dir.join(PIN),
        false,
        false,
        WAIT,
    )?))
}
/// Independent Dev evidence. A legacy store still requires its original reader.
/// Pin the command before sampling the committed log, so a transfer from the
/// command directory to the project log cannot lose the draft in between.
pub fn verify_file_draft(key: super::ProjectKey, expected: &Path, task: &str) -> CoreResult<bool> {
    if key.channel() != super::StoreChannel::Dev || key.checkout_root() != key.root() {
        return refuse("isolated_dev_store_required");
    }
    let selector = Store::open_selector(
        key,
        super::OpenMode::LiveReadOnly,
        super::READ_ACCESS_WAIT,
        WAIT,
    )?;
    if selector.key.directory() != expected {
        return refuse("isolated_dev_store_required");
    }
    if selector.version != super::file_state::VERSION {
        return Ok(false);
    }
    let checkout = selector
        .key
        .root()
        .to_str()
        .ok_or(CoreError::Refused("invalid_project"))?;
    let dir = expected.join(DIR);
    let _pin = pin_at(&dir)?;
    let mut pending = None;
    if _pin.is_some() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_name().as_encoded_bytes().starts_with(b"draft-") {
                continue;
            }
            let file = entry.path();
            if draft_display::open(&file)?.id == task {
                let command = load(&file)?;
                if command.checkout != selector.key.root()
                    || command.task != task
                    || pending.replace(command).is_some()
                {
                    return Err(INVALID);
                }
            }
        }
    }
    let identity = pending
        .as_ref()
        .map(|command| -> CoreResult<_> {
            Ok((
                command.project.as_str(),
                command.actor.as_str(),
                command.request["requestId"].as_str().ok_or(INVALID)?,
                command.created_at()?,
            ))
        })
        .transpose()?;
    let id = super::file_state::generation(&selector.db)?;
    match super::file_state::materialized_draft(expected, &id, checkout, task, identity)? {
        Some(true) => Ok(true),
        Some(false) => refuse("not_a_draft"),
        None => refuse("draft_not_observed"),
    }
}
pub fn pending_drafts(
    db: &rusqlite::Connection,
    project: &str,
    actor: &str,
    checkout: &Path,
) -> CoreResult<Vec<DraftDisplay>> {
    use rusqlite::OptionalExtension;
    let Some(root) = journal::directory(db) else {
        return Ok(Vec::new());
    };
    let mut receipt = db.prepare(
        "SELECT receipt_json FROM workspace_requests WHERE project_id=? AND actor_id=? AND request_id=? AND operation='tasks.create'",
    )?;
    let mut task = db.prepare("SELECT project_id FROM workspace_tasks WHERE task_id=?")?;
    let mut rows = Vec::new();
    for draft in draft_headers(&root, project, actor, checkout)? {
        let materialized: Option<String> = task.query_row([&draft.id], |r| r.get(0)).optional()?;
        match materialized.as_deref() {
            Some(owner) if owner == project => continue,
            Some(_) => return refuse("unauthorized"),
            None => (),
        }
        let settled: Option<String> = receipt
            .query_row((project, actor, &draft.request_id), |r| r.get(0))
            .optional()?;
        if let Some(settled) = settled {
            validate_draft_receipt(&draft, &settled)?;
            // The SQL receipt remains authoritative after a task is purged.
            continue;
        }
        rows.push(draft);
    }
    Ok(rows)
}

pub(super) fn initialize(store: &Store) -> CoreResult<()> {
    let root = store.key().directory();
    let dir = root.join(DIR);
    locks::private_directory(&dir, true)?;
    locks::open_private(&dir.join(PIN), true, false)?;
    locks::sync_directory(&dir)?;
    locks::sync_directory(&root)?;
    drain(store, |_| {})
}

pub(super) fn drain(store: &Store, mut projected: impl FnMut(&str)) -> CoreResult<()> {
    let dir = store.key().directory().join(DIR);
    locks::private_directory(&dir, false)?;
    let mut commands = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or(INVALID)?;
        if name == PIN {
            continue;
        }
        let file = entry.path();
        if name.len() == 37
            && name.starts_with('.')
            && name.ends_with(".tmp")
            && name.as_bytes()[1..33].iter().all(u8::is_ascii_hexdigit)
        {
            locks::regular(&file)?;
            fs::remove_file(file)?;
            continue;
        }
        if name.starts_with("stale-prompt-") {
            locks::regular(&file)?;
            continue;
        }
        let cmd = load(&file)?;
        if cmd.checkout != store.key().checkout_root() {
            continue;
        }
        commands.push((cmd.order, file));
    }
    commands.sort_unstable();
    for (order, file) in commands {
        let cmd = load(&file)?;
        if cmd.order != order {
            return Err(INVALID);
        }
        if let Err(error) = cmd.materialize(store) {
            if cmd.owner.is_some() && error.code() == "stale_owner_prompt" {
                let stale = quarantined(&file)?;
                if stale.try_exists()? {
                    return Err(INVALID);
                }
                super::migration::rename_new(&file, &stale)?;
                locks::sync_directory(&dir)?;
                continue;
            }
            return Err(error);
        }
        if cmd.owner.is_none() {
            projected(&cmd.task);
        }
        let _retire = AccessLock::acquire(&dir.join(PIN), false, true, WAIT)?;
        fs::remove_file(file)?;
        locks::sync_directory(&dir)?;
    }
    Ok(())
}

/// Remove claims whose exact task is being purged. The caller holds the
/// exclusive store fence and, for bound tasks, has committed deletion intent.
pub(super) fn purge_task(
    store: &Store,
    workspace: Option<(&str, &str, Option<&str>)>,
    runtime: Option<&str>,
) -> CoreResult<()> {
    let dir = store.key().directory().join(DIR);
    match dir.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(_) => locks::private_directory(&dir, false)?,
    }
    // Board readers take the pin before taking their store snapshot. Yield
    // immediately to a board reader holding it to avoid a lock-order cycle.
    let _retire = AccessLock::acquire(&dir.join(PIN), false, true, Duration::ZERO)?;
    let mut owned = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let digest = ["draft-", "prompt-", "stale-prompt-"]
            .into_iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .and_then(|suffix| suffix.strip_suffix(".json"));
        if !digest.is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            continue;
        }
        let path = entry.path();
        let command = load(&path)?;
        let matches = if command.owner.is_some() {
            runtime == Some(command.task.as_str())
                && workspace.is_none_or(|(project, _, execution)| {
                    command.project == project
                        && execution.is_some()
                        && command.request["executionId"].as_str() == execution
                })
        } else {
            workspace.is_some_and(|(project, task, _)| {
                command.project == project && command.task == task
            })
        };
        if matches {
            owned.push(path);
        }
    }
    for path in owned {
        locks::regular(&path)?;
        fs::remove_file(path)?;
    }
    // Retrying interrupted deletion must also sync names already unlinked.
    locks::sync_directory(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OpenMode, ProjectKey, StoreChannel};
    use serde_json::json;

    #[test]
    fn restart_quarantines_stale_prompts_and_purge_removes_only_the_owned_claims() -> CoreResult<()>
    {
        let project = journal::tests::Scratch::new();
        let key = ProjectKey::new(&project.0, StoreChannel::Dev)?;
        let store = Store::open(key, OpenMode::Initialize)?;
        let key = store.key().clone();
        let checkout = key.checkout_root().to_string_lossy();
        store.write(|db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                [&*checkout],
            )?;
            for (card, runtime, execution, session) in [
                ("purged", "first", "exec-1", "session-1"),
                ("retained", "second", "exec-2", "session-2"),
            ] {
                db.execute(
                    "INSERT INTO workspace_tasks(task_id,project_id,description,created_at)
                     VALUES (?,'p','Fixture','now')",
                    [card],
                )?;
                db.execute(
                    "INSERT INTO tasks VALUES (?,?,'now')",
                    (runtime, &*checkout),
                )?;
                db.execute(
                    "INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
                     VALUES (?,'COMPLETED','Fixture','now','now')",
                    [runtime],
                )?;
                db.execute(
                    "INSERT INTO task_owners VALUES (?,'owner',2,'now')",
                    [runtime],
                )?;
                db.execute(
                    "INSERT INTO workspace_executions VALUES (?,?,?,?,2,1,'now')",
                    (execution, card, runtime, session),
                )?;
                db.execute(
                    "UPDATE workspace_tasks SET execution_id=? WHERE task_id=?",
                    (execution, card),
                )?;
            }
            Ok(())
        })?;
        initialize(&store)?;
        let dir = key.directory().join(DIR);
        let prompt = |runtime: &str, execution: &str| Command {
            checkout: key.checkout_root().to_owned(),
            project: "p".into(),
            actor: "owner".into(),
            request: json!({"requestId":"same-id","action":"prompt","executionId":execution,"text":"retained text"}),
            receipt: json!({"outcome":"recorded"}),
            order: 1,
            task: runtime.into(),
            owner: Some(("owner".into(), 1)),
        };
        let first = prompt("first", "exec-1");
        let second = prompt("second", "exec-2");
        first.save(&store)?;
        second.save(&store)?;
        PUBLISHED.set(false);
        drop(store);

        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        initialize(&store)?;
        let first_path = quarantined(&first.path(&dir)?)?;
        let second_path = quarantined(&second.path(&dir)?)?;
        assert!(first_path.is_file());
        assert!(second_path.is_file());
        let expected = fs::read(&second_path)?;
        assert_eq!(
            pending_prompt(&store, "p", "owner", &first.request)
                .unwrap_err()
                .code(),
            "stale_owner_prompt"
        );
        store.purge_workspace_task("p", "purged", false)?;
        assert!(!first_path.exists());
        assert_eq!(fs::read(&second_path)?, expected);
        drop(store);

        let store = Store::open(key, OpenMode::Initialize)?;
        initialize(&store)?;
        assert!(pending_prompt(&store, "p", "owner", &first.request)?.is_none());
        assert_eq!(
            pending_prompt(&store, "p", "owner", &second.request)
                .unwrap_err()
                .code(),
            "stale_owner_prompt"
        );
        Ok(())
    }
}

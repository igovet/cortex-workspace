//! Volatile, explicitly confirmed sudo reuse. No method returns plaintext.
use super::{now_ms, open_prompts, password, Secret, CHANGED};
use crate::{local::failure, Service};
use cortex_core::{lifecycle::domain, store::executor::StoreExecutor, CoreResult};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};
use tokio::{net::UnixStream, sync::watch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Desktop,
    Phone(u64),
}

type Check = dyn Fn(&rusqlite::Transaction<'_>) -> CoreResult<()> + Send + Sync;
pub(super) struct Command {
    pub executor: Arc<StoreExecutor>,
    pub cancelled: watch::Receiver<bool>,
    pub stopped: watch::Receiver<bool>,
    pub check: Box<Check>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    project: String,
    task: String,
    uid: u32,
}

impl Scope {
    fn new(project: &str, task: &str) -> Self {
        Self {
            project: project.into(),
            task: task.into(),
            // SAFETY: geteuid has no preconditions.
            uid: unsafe { libc::geteuid() },
        }
    }

    fn aad(&self) -> Vec<u8> {
        // Registered project and task IDs are strings, not untrusted prompt text.
        json!([self.project, self.task, self.uid])
            .to_string()
            .into_bytes()
    }
}

struct Entry {
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
    deadline: Instant,
    expires_at: u64,
    task_generation: i64,
    executor: Weak<StoreExecutor>,
    from_phone: bool,
}

struct Vault {
    key: Option<Secret>,
    entries: BTreeMap<Scope, Entry>,
    phone_generation: u64,
    closed: bool,
}

static VAULT: Mutex<Vault> = Mutex::new(Vault {
    key: None,
    entries: BTreeMap::new(),
    phone_generation: 0,
    closed: true,
});

fn vault() -> MutexGuard<'static, Vault> {
    VAULT.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn configure() {
    let mut v = vault();
    v.clear_phones();
    v.entries.clear();
    let mut key = Secret::zeroed(32);
    v.key = SystemRandom::new().fill(&mut key.0).ok().map(|()| key);
    v.closed = false;
}

pub(crate) fn close() {
    let mut v = vault();
    v.closed = true;
    v.entries.clear();
    v.key = None;
    CHANGED.notify_one();
}

pub(crate) fn phone_origin() -> Origin {
    Origin::Phone(vault().phone_generation)
}

pub(crate) fn revoke_phones() {
    vault().clear_phones();
    CHANGED.notify_one();
}

/// Apply the setting under the same lock as protected dispatch.
pub(super) fn set_phone_allowed(allowed: bool) {
    let mut v = vault();
    super::PHONE.store(allowed, super::Ordering::SeqCst);
    if !allowed {
        v.clear_phones();
    }
    CHANGED.notify_one();
}

pub(crate) fn revoke_project(project: &str) {
    vault().entries.retain(|scope, _| scope.project != project);
    CHANGED.notify_one();
}

pub(super) fn with_phone_permission<T>(
    origin: Origin,
    action: impl FnOnce() -> T,
) -> io::Result<T> {
    let v = vault();
    v.authorize(origin)?;
    Ok(action())
}

impl Vault {
    fn authorize(&self, origin: Origin) -> io::Result<()> {
        if let Origin::Phone(generation) = origin {
            if generation != self.phone_generation || !super::phone_allowed() {
                return Err(failure("remote_operation_refused"));
            }
        }
        Ok(())
    }

    fn clear_phones(&mut self) {
        self.phone_generation += 1;
        // Phone-origin entries are tracked separately from desktop entries.
        self.entries.retain(|_, entry| !entry.from_phone);
    }

    fn key(&self) -> io::Result<LessSafeKey> {
        self.key
            .as_ref()
            .and_then(|key| UnboundKey::new(&AES_256_GCM, key.bytes()).ok())
            .map(LessSafeKey::new)
            .ok_or_else(unavailable)
    }

    fn visible(&self, scope: &Scope, now: Instant) -> Option<&Entry> {
        self.entries.get(scope).filter(|entry| entry.deadline > now)
    }

    fn encrypt(&self, scope: &Scope, frame: &Secret) -> io::Result<([u8; 12], Vec<u8>)> {
        let (key, mut nonce) = (self.key()?, [0; 12]);
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| unavailable())?;
        let mut encrypted = Secret::zeroed(frame.bytes().len() + AES_256_GCM.tag_len());
        let (body, tag) = encrypted.0.split_at_mut(frame.bytes().len());
        body.copy_from_slice(frame.bytes());
        let auth = key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(scope.aad()),
                body,
            )
            .map_err(|_| unavailable())?;
        tag.copy_from_slice(auth.as_ref());
        Ok((nonce, std::mem::take(&mut encrypted.0)))
    }

    fn decrypt(&self, scope: &Scope, entry: &Entry) -> io::Result<(Secret, usize)> {
        let key = self.key()?;
        let mut frame = Secret(entry.ciphertext.clone());
        let len = key
            .open_in_place(
                Nonce::assume_unique_for_key(entry.nonce),
                Aad::from(scope.aad()),
                &mut frame.0,
            )
            .map_err(|_| unavailable())?
            .len();
        Ok((frame, len))
    }
}

fn unavailable() -> io::Error {
    failure("saved_unavailable")
}

enum Action {
    Remember(Secret, Duration),
    UseSaved,
}

fn duration(hours: Option<u64>) -> Option<Duration> {
    match hours {
        Some(hours @ (1 | 3 | 8 | 24)) => Some(Duration::from_secs(hours * 3600)),
        _ => None,
    }
}

pub(super) fn prompt_id(params: &Value) -> Option<&str> {
    params["promptId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A shape check for the paired tunnel, before forwarding. The service still
/// validates the password bounds and the live authority at actual delivery.
pub(crate) fn phone_shape(method: &str, params: &Value, allowed: bool) -> bool {
    if method == "askpass.forget" {
        return params == &json!({});
    }
    let Some(map) = params.as_object() else {
        return false;
    };
    allowed
        && prompt_id(params).is_some()
        && match method {
            "askpass.remember" => {
                map.len() == 3
                    && params["password"].is_string()
                    && duration(params["hours"].as_u64()).is_some()
            }
            "askpass.useSaved" => map.len() == 1,
            _ => false,
        }
}

fn parse(method: &str, mut params: Value) -> io::Result<(String, Action)> {
    let invalid = || failure("invalid_params");
    let map = params.as_object_mut().ok_or_else(invalid)?;
    let len = map.len();
    let typed = match map.remove("password") {
        Some(Value::String(text)) => Some(Secret::new(text)),
        _ => None,
    };
    let id = prompt_id(&params).ok_or_else(invalid)?.to_owned();
    let action = match (method, len, typed) {
        ("askpass.remember", 3, Some(typed)) => {
            let ttl = duration(params["hours"].as_u64()).ok_or_else(invalid)?;
            Action::Remember(password(typed)?, ttl)
        }
        ("askpass.useSaved", 1, None) => Action::UseSaved,
        _ => return Err(invalid()),
    };
    Ok((id, action))
}

/// Current active task and its last reopen event. A terminal task that was
/// reopened between sweeps must not recover a password from its previous run.
fn task_generation(db: &rusqlite::Connection, task: &str) -> CoreResult<Option<i64>> {
    if domain::task_tx(db, task)?.0.terminal() {
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
         AND type='TASK_REOPENED'),0) WHERE NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?1)",
        [task],
        |r| r.get(0),
    ).optional()?)
}

pub(super) fn availability(project: &str, task: &str) -> Option<u64> {
    let v = vault();
    v.visible(&Scope::new(project, task), Instant::now())
        .map(|e| e.expires_at)
}

/// Called before publishing a later prompt in the very same command channel.
/// Remove only the enrollment that was actually used, not a newer enrollment
/// independently confirmed on another command.
pub(super) fn repeat(used: &ScopeUse) {
    let mut v = vault();
    if v.entries
        .get(&used.scope)
        .is_some_and(|e| e.nonce == used.nonce)
    {
        v.entries.remove(&used.scope);
    }
}

pub(super) struct ScopeUse {
    scope: Scope,
    nonce: [u8; 12],
}

/// Reject an already disconnected request/helper without consuming a byte.
pub(super) fn connected(fd: BorrowedFd<'_>) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: p points to one initialized descriptor and no wait is requested.
    unsafe { libc::poll(&mut p, 1, 0) == 0 }
}

pub(crate) async fn request(
    service: Arc<Service>,
    method: &str,
    params: Value,
    origin: Origin,
    caller: OwnedFd,
) -> io::Result<Value> {
    if method == "askpass.forget" {
        if params != json!({}) {
            return Err(failure("invalid_params"));
        }
        let mut v = vault();
        v.entries.retain(|_, entry| entry.deadline > Instant::now());
        let forgotten = !v.entries.is_empty();
        v.entries.clear();
        CHANGED.notify_one();
        return Ok(json!({"forgotten":forgotten}));
    }
    let (id, action) = parse(method, params)?;
    let authority = if matches!(origin, Origin::Phone(_)) {
        Some(service.remote_authority.clone().read_owned().await)
    } else {
        None
    };
    vault().authorize(origin)?;
    let command = {
        let open = open_prompts();
        let prompt = open
            .get(&id)
            .filter(|p| p.expires > Instant::now())
            .ok_or_else(|| failure("unknown_sudo_prompt"))?;
        prompt.command.clone().ok_or_else(unavailable)?
    };
    // The writer lane serializes the authorization check against Core task,
    // access and command state transitions. No secret is written to the store.
    let dispatch = command
        .executor
        .clone()
        .publication(move |store| {
            let _authority = authority;
            store.write(move |db| Ok(deliver(&service, &command, db, &id, action, origin, caller)))
        })
        .map_err(crate::local::core_failure)?;
    dispatch
        .await
        .map_err(|_| unavailable())?
        .map_err(crate::local::core_failure)??;
    Ok(json!({"outcome":"answered"}))
}

fn deliver(
    service: &Service,
    command: &Arc<Command>,
    db: &rusqlite::Transaction<'_>,
    id: &str,
    action: Action,
    origin: Origin,
    caller: OwnedFd,
) -> io::Result<()> {
    // Lock order: service registry, open prompt, vault. Never block the Core
    // writer on a registry operation that could itself be awaiting the writer.
    let registry = service.state.try_lock().map_err(|_| unavailable())?;
    let mut open = open_prompts();
    let prompt = open
        .get_mut(id)
        .filter(|p| p.expires > Instant::now())
        .filter(|p| p.command.as_ref().is_some_and(|c| Arc::ptr_eq(c, command)))
        .ok_or_else(|| failure("unknown_sudo_prompt"))?;
    let project = registry
        .projects
        .iter()
        .find(|p| p.canonical_root == prompt.root)
        .ok_or_else(unavailable)?;
    let scope = Scope::new(&project.project_id, &prompt.task);
    let mut v = vault();
    v.authorize(origin)?;
    service.accepting()?;
    // Keep cancellation senders ordered with actual delivery, not merely the
    // decision to queue a response.
    let (cancelled, stopped) = (command.cancelled.borrow(), command.stopped.borrow());
    if v.closed || *cancelled || *stopped || !connected(caller.as_fd()) {
        return Err(unavailable());
    }
    let generation = task_generation(db, &scope.task).map_err(|_| unavailable())?;
    if v.entries.get(&scope).is_some_and(|entry| {
        Some(entry.task_generation) != generation || entry.deadline <= Instant::now()
    }) {
        v.entries.remove(&scope);
        CHANGED.notify_one();
    }
    let generation = generation.ok_or_else(unavailable)?;
    (command.check)(db).map_err(|_| unavailable())?;
    let (frame, len, replacement, used) = match action {
        Action::Remember(secret, ttl) => {
            let frame = super::password_frame(secret);
            let (nonce, ciphertext) = v.encrypt(&scope, &frame)?;
            let entry = Entry {
                nonce,
                ciphertext,
                deadline: Instant::now() + ttl,
                expires_at: (now_ms() + ttl.as_millis()) as u64,
                task_generation: generation,
                executor: Arc::downgrade(&command.executor),
                from_phone: matches!(origin, Origin::Phone(_)),
            };
            let len = frame.bytes().len();
            (frame, len, Some(entry), None)
        }
        Action::UseSaved => {
            if prompt
                .invocation
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .answered
            {
                return Err(unavailable());
            }
            let entry = v.visible(&scope, Instant::now()).ok_or_else(unavailable)?;
            let (frame, len) = v.decrypt(&scope, entry)?;
            (frame, len, None, Some((entry.nonce, entry.deadline)))
        }
    };
    if !prompt.helper_current() || prompt.expires <= Instant::now() {
        return Err(failure("unknown_sudo_prompt"));
    }
    if used.is_some_and(|(_, deadline)| deadline <= Instant::now()) {
        return Err(unavailable());
    }
    if !connected(caller.as_fd()) {
        return Err(unavailable());
    }
    // Consume this exact prompt. The helper requires a complete frame before
    // it writes anything to sudo. Never retry even a partial socket write.
    let prompt = open.remove(id).expect("prompt is held under the same lock");
    CHANGED.notify_one();
    if !write_once(&prompt.stream, &frame.bytes()[..len]) {
        let _ = prompt.answer.send(super::Answer::DeliveryFailed);
        return Err(failure("unknown_sudo_prompt"));
    }
    if let Some(entry) = replacement {
        v.entries.insert(scope.clone(), entry);
    }
    let mut invocation = prompt.invocation.lock().unwrap_or_else(|e| e.into_inner());
    invocation.answered = true;
    if let Some((nonce, _)) = used {
        invocation.saved = Some(ScopeUse { scope, nonce });
    }
    let _ = prompt.answer.send(super::Answer::Delivered);
    Ok(())
}

fn write_once(stream: &UnixStream, bytes: &[u8]) -> bool {
    // SAFETY: bytes points to a valid buffer for the duration of this syscall.
    let n = unsafe {
        libc::send(
            stream.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    n == bytes.len() as isize
}

/// Erase expired or invalid task entries even when no prompt or client is open.
pub(crate) async fn sweep() {
    let scopes: Vec<_> = {
        let mut v = vault();
        let old_len = v.entries.len();
        v.entries.retain(|_, e| e.deadline > Instant::now());
        if v.entries.len() != old_len {
            CHANGED.notify_one();
        }
        v.entries
            .iter()
            .map(|(scope, e)| {
                (
                    scope.clone(),
                    e.nonce,
                    e.task_generation,
                    e.executor.clone(),
                )
            })
            .collect()
    };
    for (scope, nonce, generation, executor) in scopes {
        let current = if let Some(executor) = executor.upgrade() {
            let task = scope.task.clone();
            match executor.read(move |db| task_generation(db, &task)) {
                Ok(reply) => reply.await.ok().and_then(Result::ok).flatten(),
                Err(_) => None,
            }
        } else {
            None
        };
        if current != Some(generation) {
            repeat(&ScopeUse { scope, nonce });
            CHANGED.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_saved_request_shapes_and_phone_gate() {
        for hours in [1, 3, 8, 24] {
            let params = json!({"promptId":"abcd","password":"fixture","hours":hours});
            assert!(phone_shape("askpass.remember", &params, true));
            assert!(!phone_shape("askpass.remember", &params, false));
            assert!(matches!(parse("askpass.remember", params),
                Ok((_, Action::Remember(_, ttl))) if ttl.as_secs() == hours * 3600));
        }
        for bad in [
            json!({"promptId":"abcd","password":"fixture"}),
            json!({"promptId":"abcd","password":"fixture","hours":"3"}),
            json!({"promptId":"abcd","password":"fixture","hours":3.0}),
            json!({"promptId":"abcd","password":"fixture","hours":2}),
            json!({"promptId":"abcd","password":"fixture","hours":3,"projectId":"other"}),
            json!({"promptId":"unknown!","password":"fixture","hours":3}),
        ] {
            assert_eq!(
                parse("askpass.remember", bad.clone())
                    .err()
                    .unwrap()
                    .to_string(),
                "invalid_params"
            );
            assert!(!phone_shape("askpass.remember", &bad, true));
        }
        for bad in [
            "",
            "one\ntwo",
            "nul\0",
            &"x".repeat(super::super::PASSWORD_BYTES + 1),
        ] {
            let params = json!({"promptId":"abcd","password":bad,"hours":1});
            assert_eq!(
                parse("askpass.remember", params).err().unwrap().to_string(),
                "invalid_sudo_password"
            );
        }

        let id = json!({"promptId":"abcd"});
        assert!(phone_shape("askpass.useSaved", &id, true));
        assert!(!phone_shape("askpass.useSaved", &id, false));
        assert!(parse("askpass.useSaved", id).is_ok());
        for extra in [
            json!({"promptId":"abcd","password":"fixture"}),
            json!({"promptId":"abcd","cancel":true}),
        ] {
            assert!(!phone_shape("askpass.useSaved", &extra, true));
            assert!(parse("askpass.useSaved", extra).is_err());
        }
        assert!(phone_shape("askpass.forget", &json!({}), false));
        assert!(!phone_shape("askpass.forget", &json!({"taskId":"t"}), true));
    }

    #[test]
    fn aead_scope_fixed_deadline_and_phone_revocation() {
        let mut v = Vault {
            key: Some(Secret(vec![42; 32])),
            entries: BTreeMap::new(),
            phone_generation: 9,
            closed: false,
        };
        let scope = Scope::new("p1", "t1");
        let desktop = Scope::new("p1", "t2");
        let foreign = Scope::new("p2", "t1");
        let other_user = Scope {
            uid: scope.uid.wrapping_add(1),
            ..scope.clone()
        };
        let frame = super::super::password_frame(Secret::new("fixture".into()));
        let (nonce, ciphertext) = v.encrypt(&scope, &frame).unwrap();
        assert_ne!(v.encrypt(&scope, &frame).unwrap().0, nonce);
        assert!(!ciphertext
            .windows(frame.bytes().len())
            .any(|bytes| bytes == frame.bytes()));
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3600);
        let entry = |from_phone| Entry {
            nonce,
            ciphertext: ciphertext.clone(),
            deadline,
            expires_at: 123,
            task_generation: 0,
            executor: Weak::new(),
            from_phone,
        };
        v.entries.insert(scope.clone(), entry(true));
        v.entries.insert(desktop.clone(), entry(false));
        let stored = v.visible(&scope, now).unwrap();
        let (plain, len) = v.decrypt(&scope, stored).unwrap();
        assert_eq!(&plain.bytes()[..len], frame.bytes());
        assert!(v.decrypt(&desktop, stored).is_err());
        assert!(v.decrypt(&foreign, stored).is_err());
        assert!(v.decrypt(&other_user, stored).is_err());
        assert!(v.visible(&foreign, now).is_none());
        assert!(v.visible(&other_user, now).is_none());
        // Lookup and decryption do not slide the expiry.
        assert!(v
            .visible(&scope, deadline - Duration::from_millis(1))
            .is_some());
        assert!(v.visible(&scope, deadline).is_none());
        let mut tampered = entry(true);
        tampered.ciphertext[0] ^= 1;
        assert!(v.decrypt(&scope, &tampered).is_err());

        v.clear_phones();
        assert!(v.authorize(Origin::Phone(9)).is_err());
        assert!(v.visible(&scope, now).is_none());
        assert!(v.visible(&desktop, now).is_some());
        v.key = None;
        assert!(v.decrypt(&scope, &entry(true)).is_err());
    }

    #[test]
    fn terminal_stopped_unknown_and_reopened_tasks_cannot_reuse_old_entries() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks(task_id TEXT, state TEXT, revision INTEGER);
            CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT);
            CREATE TABLE task_stopped(task_id TEXT);
            INSERT INTO runtime_tasks VALUES ('t','EXECUTING',1);",
        )
        .unwrap();
        assert!(task_generation(&db, "missing").is_err());
        assert_eq!(task_generation(&db, "t").unwrap(), Some(0));
        db.execute_batch("INSERT INTO task_stopped VALUES ('t');")
            .unwrap();
        assert_eq!(task_generation(&db, "t").unwrap(), None);
        db.execute_batch("DELETE FROM task_stopped; UPDATE runtime_tasks SET state='COMPLETED';")
            .unwrap();
        assert_eq!(task_generation(&db, "t").unwrap(), None);
        db.execute_batch(
            "UPDATE runtime_tasks SET state='RECOVERING';
            INSERT INTO runtime_events VALUES (42,'t','TASK_REOPENED');",
        )
        .unwrap();
        assert_eq!(task_generation(&db, "t").unwrap(), Some(42));
    }
}

//! Between ordered operations the writer can keep syncing independent
//! messages while another SQLite connection owns the write lock.
use super::streams::{Pending, Prepare};
use super::{CoreError, CoreResult, Deferred, Store, StreamAppend, StreamPublish};
use crate::store::{
    journal::{self, stream},
    locks::AccessLock,
};
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

const INDEX_WINDOW: Duration = Duration::from_millis(120);
const APPEND_LIMIT: usize = 4;
pub(super) const APPEND_POLL: Duration = Duration::from_millis(10);
const RETRY: Duration = Duration::from_millis(40);
const MAX_CHUNKS: usize = 128;
// Leave room for metadata in the 58,000-byte history wire page.
const MAX_TEXT: usize = 32 * 1024;

fn wire_parts(text: &str, mut emit: impl FnMut(&str, usize) -> CoreResult<()>) -> CoreResult<()> {
    let mut size = 0;
    let mut start = 0;
    for (offset, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if size + bytes > MAX_TEXT {
            emit(&text[start..offset], size)?;
            start = offset;
            size = 0;
        }
        size += bytes;
    }
    emit(&text[start..], size)
}

#[derive(Clone)]
pub struct LiveTarget {
    pub session: String,
    pub seq: i64,
    pub message_id: String,
}
type Bind = Box<dyn FnOnce(&rusqlite::Connection) -> CoreResult<Vec<LiveTarget>> + Send>;
pub(super) type FileBind = Box<dyn FnOnce(&super::FileDisplay<'_>) -> CoreResult<Vec<LiveTarget>> + Send>;
pub(super) struct Input {
    pub file_bind: Option<FileBind>,
    pub key: String,
    pub text: Box<dyn FnOnce() -> String + Send>,
    pub bind: Bind,
}

struct Message {
    task: String,
    key: String,
    at: String,
    targets: Vec<(LiveTarget, stream::Range)>,
    sealed: Vec<(LiveTarget, String, String)>,
    chunks: usize,
    bytes: usize,
}
impl Message {
    fn new(task: String, key: String, targets: Vec<LiveTarget>) -> Self {
        Self {
            task,
            key,
            at: crate::now(),
            targets: targets
                .into_iter()
                .map(|t| (t, stream::Range::default()))
                .collect(),
            sealed: Vec::new(),
            chunks: 0,
            bytes: 0,
        }
    }
    fn append(&mut self, root: &Path, text: &str) -> CoreResult<()> {
        wire_parts(text, |part, size| self.append_part(root, part, size))
    }
    fn append_part(&mut self, root: &Path, text: &str, size: usize) -> CoreResult<()> {
        // Rotate without asking SQLite for the next sequence. A blocked
        // index retains only compact references to the sealed ranges.
        if self.chunks != 0
            && (self.chunks >= MAX_CHUNKS
                || self.bytes + size > MAX_TEXT
                || self
                    .targets
                    .iter()
                    .any(|(t, _)| t.session.len() + t.message_id.len() + self.at.len() > 16384))
        {
            for (t, range) in &mut self.targets {
                self.sealed
                    .push((t.clone(), range.pointer()?, self.at.clone()));
                t.seq = t
                    .seq
                    .checked_add(1)
                    .ok_or(CoreError::Refused("history_stream_sequence_conflict"))?;
                *range = stream::Range::default();
            }
            self.at = crate::now();
            self.bytes = 0;
            self.chunks = 0;
        }
        for (t, range) in &mut self.targets {
            range.push(root, &t.session, t.seq, &t.message_id, text, &self.at)?;
        }
        self.chunks += 1;
        self.bytes += size;
        Ok(())
    }
    fn publish(&self, db: &rusqlite::Connection) -> CoreResult<()> {
        for (t, pointer, at) in &self.sealed {
            stream::publish(db, &t.session, t.seq, &t.message_id, pointer, at)?;
        }
        for (t, range) in &self.targets {
            stream::publish(
                db,
                &t.session,
                t.seq,
                &t.message_id,
                &range.pointer()?,
                &self.at,
            )?;
        }
        Ok(())
    }
}
impl Input {
    // An ordinary write already waiting forms an immediate publication fence.
    pub(super) fn single(self, db: &rusqlite::Connection) -> CoreResult<StreamAppend> {
        let root =
            journal::directory(db).ok_or(CoreError::Refused("history_stream_root_missing"))?;
        let text = (self.text)();
        let mut message = Message::new(String::new(), self.key, (self.bind)(db)?);
        Ok(Box::new(move || {
            message.append(&root, &text)?;
            Ok(
                Box::new(move |db: &rusqlite::Transaction<'_>| message.publish(db))
                    as StreamPublish,
            )
        }))
    }
}

#[derive(Default)]
pub(super) struct Buffer {
    pub(super) pool: std::sync::Weak<Deferred>,
    // Only the writer touches the index. A task awaiting an append keeps
    // its original position in the display FIFO for all subsequent work.
    running: HashMap<String, std::thread::JoinHandle<CoreResult<Message>>>,
    messages: Vec<Message>,
    by_task: HashMap<String, usize>,
    deadline: Option<Instant>,
    last_append: Option<Instant>,
    access: Option<AccessLock>,
    // Valid only until an ordered operation or an idle timeout. The
    // scheduler lease and shared purge fence span this entire interval.
    warm: HashMap<String, (String, Vec<LiveTarget>)>,
    expires: Option<Instant>,
}
impl Drop for Buffer {
    fn drop(&mut self) {
        // Never detach an append on an error path. The shared access fence
        // and scheduler lease must outlive the last possible file mutation.
        for (_, handle) in self.running.drain() {
            let _ = handle.join();
        }
    }
}

impl Buffer {
    fn reset(&mut self) {
        let pool = self.pool.clone();
        *self = Self::default();
        self.pool = pool;
    }
    fn publish_files(&self, store: &Store, messages: &[Message]) -> CoreResult<bool> {
        let Some(pool) = self.pool.upgrade() else {
            return Ok(false);
        };
        if store.file_state.is_none()
            || messages
                .iter()
                .any(|m| m.task.is_empty() || m.targets.len() + m.sealed.len() > 64)
        {
            return Ok(false);
        }
        let mut jobs = Vec::with_capacity(messages.len());
        for message in messages {
            let mut rows = message.sealed.clone();
            for (target, range) in &message.targets {
                rows.push((target.clone(), range.pointer()?, message.at.clone()));
            }
            jobs.push(super::history::live_ranges(message.task.clone(), rows));
        }
        // Each task uses its own borrowed history worker. A partial failure
        // fences the writer; never retry the entire group after publication.
        pool.commit_history(store, jobs, None)?;
        Ok(true)
    }

    pub(super) fn slots(&self) -> usize {
        APPEND_LIMIT - self.running.len()
    }

    pub(super) fn appending(&self, task: &str) -> bool {
        self.running.contains_key(task)
    }

    pub(super) fn active(&self) -> bool {
        !self.running.is_empty()
    }

    pub(super) fn can_display(&self, task: &str) -> bool {
        !self.running.contains_key(task) && !self.by_task.contains_key(task)
    }

    pub(super) fn invalidate(&mut self, task: &str) {
        debug_assert!(self.can_display(task));
        self.warm.remove(task);
    }

    pub(super) fn available(&self, task: &str, key: &str) -> bool {
        !self.running.contains_key(task)
            && self
                .by_task
                .get(task)
                .is_none_or(|&i| self.messages[i].key == key)
    }

    pub(super) fn collect(&mut self, wait: bool) -> CoreResult<()> {
        let ready: Vec<_> = self
            .running
            .iter()
            .filter(|(_, handle)| wait || handle.is_finished())
            .map(|(task, _)| task.clone())
            .collect();
        for task in ready {
            let message = self
                .running
                .remove(&task)
                .unwrap()
                .join()
                .map_err(|_| CoreError::Refused("history_stream_failed"))??;
            self.by_task.insert(task, self.messages.len());
            self.messages.push(message);
        }
        Ok(())
    }

    pub(super) fn include_tasks(&self, tasks: &mut std::collections::HashSet<String>) {
        tasks.extend(
            self.by_task
                .keys()
                .chain(self.warm.keys())
                .chain(self.running.keys())
                .cloned(),
        );
    }
    pub fn due(&self) -> Option<Duration> {
        self.deadline
            .or(self.expires)
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    // A steering message consumes a sequence only on its own task. Drop
    // that binding even if its last range has already been published.
    pub(super) fn publish_task(&mut self, store: &Store, task: &str) -> CoreResult<()> {
        self.warm.remove(task);
        let message = if let Some(handle) = self.running.remove(task) {
            handle
                .join()
                .map_err(|_| CoreError::Refused("history_stream_failed"))??
        } else if let Some(index) = self.by_task.remove(task) {
            for other in self.by_task.values_mut() {
                if *other > index {
                    *other -= 1;
                }
            }
            self.messages.remove(index)
        } else {
            return Ok(());
        };
        if !self.publish_files(store, std::slice::from_ref(&message))? {
            store.write(|tx| message.publish(tx))?;
        }
        if !self.active() && self.messages.is_empty() && self.warm.is_empty() {
            self.reset();
        }
        Ok(())
    }

    pub fn publish(&mut self, store: &Store, wait: bool) -> CoreResult<()> {
        self.collect(wait)?;
        if self.messages.is_empty() {
            if self.active() {
                self.deadline = Some(Instant::now() + APPEND_POLL);
                return Ok(());
            }
            self.reset();
            return Ok(());
        }
        // Retry only a refused BEGIN. A body or COMMIT failure must fence
        // subsequent writes until startup recovery verifies the durable tail.
        let result = if self.publish_files(store, &self.messages)? {
            Ok(())
        } else {
            store.write_tracked_inner(false, !wait, |tx, deltas| {
                for (index, m) in self.messages.iter().enumerate() {
                    if index > 0 {
                        deltas.capture(store, tx)?;
                    }
                    m.publish(tx)?;
                }
                Ok(((), true))
            })
        };
        if matches!(result, Err(CoreError::Refused("stream_index_busy"))) {
            self.deadline = Some(Instant::now() + RETRY);
            return Ok(());
        }
        result?;
        if wait {
            self.reset();
        } else {
            // Only reuse bindings for streams present in this publication.
            // Advancing the last range yields the next position without a
            // SELECT on each wave of a continuous response.
            self.warm.clear();
            for (task, index) in self.by_task.drain() {
                let message = &mut self.messages[index];
                let mut next = Vec::new();
                for (mut t, _) in message.targets.drain(..) {
                    t.seq = t
                        .seq
                        .checked_add(1)
                        .ok_or(CoreError::Refused("history_stream_sequence_conflict"))?;
                    next.push(t);
                }
                self.warm
                    .insert(task, (std::mem::take(&mut message.key), next));
            }
            self.messages.clear();
            self.deadline = self.active().then(|| Instant::now() + APPEND_POLL);
            self.expires = Some(Instant::now() + INDEX_WINDOW);
        }
        Ok(())
    }

    pub fn drain(&mut self, store: &Store, jobs: Vec<Pending>) -> CoreResult<()> {
        self.drain_inner(store, jobs, false)
    }

    pub(super) fn drain_workspace(
        &mut self,
        deferred: &Deferred,
        store: &Store,
        jobs: Vec<Pending>,
    ) -> CoreResult<()> {
        if jobs.iter().all(|job| job.history.is_some()) {
            for job in &jobs {
                self.invalidate(job.task.as_deref().unwrap());
            }
            return deferred.commit_history(store, jobs, None);
        }
        if jobs.iter().all(|job| job.prepare.is_none()) {
            for job in &jobs {
                let task = job.task.as_ref().expect("task-scoped display");
                debug_assert!(self.can_display(task));
                // A tool row consumes the same session sequence as text.
                self.warm.remove(task);
            }
            return deferred.commit_task_displays(store, jobs);
        }
        self.drain_inner(store, jobs, true)
    }

    fn drain_inner(
        &mut self,
        store: &Store,
        mut jobs: Vec<Pending>,
        independent: bool,
    ) -> CoreResult<()> {
        // A different message on the same task may need the preceding
        // message ID. A tool update can also depend on its prior call.
        let mut keys = HashMap::new();
        for p in &jobs {
            let (Some(task), Some(Prepare::Live(input))) = (&p.task, &p.prepare) else {
                self.publish(store, true)?;
                return super::commit_deferred(store, jobs);
            };
            if keys
                .insert(task, &input.key)
                .is_some_and(|k| k != &input.key)
            {
                self.publish(store, true)?;
                return super::commit_deferred(store, jobs);
            }
            if self
                .by_task
                .get(task)
                .is_some_and(|&i| self.messages[i].key != input.key)
            {
                self.publish(store, true)?;
            }
        }
        if self.access.is_none() {
            self.access = store.access()?;
        }
        let mut inputs = Vec::new();
        for p in jobs.drain(..) {
            let Some(Prepare::Live(input)) = p.prepare else {
                unreachable!()
            };
            let task = p.task.unwrap();
            if let Some((key, targets)) = self.warm.remove(&task) {
                if key == input.key {
                    self.by_task.insert(task.clone(), self.messages.len());
                    self.messages.push(Message::new(task.clone(), key, targets));
                }
            }
            let mut bind = Some(input.bind);
            if !self.by_task.contains_key(&task) {
                if let Some(file_bind) = input.file_bind {
                    match store.with_file_display_reader(&task, file_bind) {
                        Ok(Some(targets)) => {
                            bind = None;
                            if !targets.is_empty() {
                                self.by_task.insert(task.clone(), self.messages.len());
                                self.messages.push(Message::new(task.clone(),input.key.clone(),targets));
                            }
                        }
                        Ok(None) | Err(CoreError::Refused("unsupported_display_client")) => {}
                        Err(CoreError::Refused("native_activity_binding_invalid" | "native_activity_binding_ambiguous")) => bind = None,
                        Err(error) => return Err(error),
                    }
                }
            }
            inputs.push((task, input.key, (input.text)(), bind));
        }
        if inputs
            .iter()
            .any(|(task, _, _, bind)| bind.is_some() && !self.by_task.contains_key(task))
        {
            store.read(|db| {
                for (task, key, _, bind) in &mut inputs {
                    if self.by_task.contains_key(task) {
                        continue;
                    }
                    let Some(bind) = bind.take() else {continue};
                    let targets = match bind(db) {
                        Ok(t) if !t.is_empty() => t,
                        Ok(_)
                        | Err(CoreError::Refused(
                            "native_activity_binding_invalid" | "native_activity_binding_ambiguous",
                        )) => continue,
                        Err(e) => return Err(e),
                    };
                    self.by_task.insert(task.clone(), self.messages.len());
                    self.messages
                        .push(Message::new(task.clone(), key.clone(), targets));
                }
                Ok(())
            })?;
        }
        if self.messages.is_empty() {
            if !self.active() {
                self.reset();
            }
            return Ok(());
        }
        let now = Instant::now();
        let idle = self
            .last_append
            .is_none_or(|last| now.duration_since(last) >= INDEX_WINDOW);
        self.last_append = Some(now);
        self.deadline
            .get_or_insert(if idle { now } else { now + INDEX_WINDOW });
        let mut chunks: HashMap<usize, Vec<String>> = HashMap::new();
        for (task, _, text, _) in inputs {
            let Some(&i) = self.by_task.get(&task) else {
                continue;
            };
            let parts = chunks.entry(i).or_default();
            if let Some(previous) = parts
                .last_mut()
                .filter(|s| s.len() + text.len() <= MAX_TEXT)
            {
                previous.push_str(&text);
            } else {
                parts.push(text);
            }
        }
        let root = store.key().directory();
        if independent {
            // The scheduler selected only free tasks, up to the number of
            // available slots. Keep earlier ready ranges for index retries.
            let mut messages: Vec<_> = self.messages.drain(..).map(Some).collect();
            for (task, i) in std::mem::take(&mut self.by_task) {
                let mut message = messages[i].take().unwrap();
                let Some(parts) = chunks.remove(&i) else {
                    self.by_task.insert(task, self.messages.len());
                    self.messages.push(message);
                    continue;
                };
                if self.slots() == 0 || self.running.contains_key(&task) {
                    return Err(CoreError::Refused("history_stream_failed"));
                }
                let root = root.clone();
                let handle = std::thread::Builder::new()
                    .name("history-live".into())
                    .spawn(move || {
                        for part in parts {
                            message.append(&root, &part)?;
                        }
                        Ok(message)
                    })?;
                self.running.insert(task, handle);
            }
            return Ok(());
        }
        // Keep per-task ordering even when a burst hit the RAM chunk limit.
        // Never sync under a read snapshot or BEGIN IMMEDIATE.
        let mut active: Vec<_> = self
            .messages
            .iter_mut()
            .enumerate()
            .filter_map(|(i, m)| chunks.remove(&i).map(|c| (m, c)))
            .collect();
        for group in active.chunks_mut(APPEND_LIMIT) {
            std::thread::scope(|scope| -> CoreResult<()> {
                let mut handles = Vec::new();
                for (m, parts) in group {
                    let root = &root;
                    let run = move || -> CoreResult<()> {
                        for part in parts {
                            m.append(root, part)?;
                        }
                        Ok(())
                    };
                    handles.push(
                        std::thread::Builder::new()
                            .name("history-live".into())
                            .spawn_scoped(scope, run)?,
                    );
                }
                for h in handles {
                    h.join()
                        .map_err(|_| CoreError::Refused("history_stream_failed"))??;
                }
                Ok(())
            })?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        executor::StoreExecutor,
        journal::{self, tests::Scratch},
        ProjectKey, StoreChannel,
    };

    #[test]
    fn full_live_slots_allow_peer_prompt_and_draft_before_control_fence() -> CoreResult<()> {
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, OpenOptionsExt},
            sync::mpsc,
        };
        use tokio::time::timeout;

        let scratch = Scratch::new();
        let key = ProjectKey::new(scratch.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_workspace(key.clone())?;
        let root = key.checkout_root().to_string_lossy().into_owned();
        executor.write(move |tx| {
            tx.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)", [&root])?;
            for i in 0..=APPEND_LIMIT {
                let id = i.to_string();
                tx.execute("INSERT INTO tasks VALUES (?,?,'now')", (&id, &root))?;
                tx.execute("INSERT INTO acp_host_sessions VALUES (?1,?2,?1,'{}','{}','[]','now',NULL)", (&id, &root))?;
            }
            tx.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                        VALUES ('card','p','peer','exec','now')", [])?;
            tx.execute("INSERT INTO workspace_executions VALUES ('exec','card',?1,?1,1,1,'now')",
                [APPEND_LIMIT.to_string()])?;
            Ok(())
        })?.blocking_recv().unwrap()?;
        let dir = key.directory().join("history-jsonl");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let mut locks = Vec::new();
        let limit = Duration::from_secs(5);
        for i in 0..APPEND_LIMIT {
            let id = i.to_string();
            let file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(dir.join(format!("{}.jsonl", stream::name(&id))))?;
            file.lock()?;
            locks.push(file);
            let (entered, started) = mpsc::channel();
            let session = id.clone();
            executor.write_live(
                &id,
                "m".into(),
                move || {
                    entered.send(()).unwrap();
                    "blocked".into()
                },
                move |_| {
                    Ok(vec![LiveTarget {
                        session,
                        seq: 0,
                        message_id: "m".into(),
                    }])
                },
                |_| panic!("unexpected fallback"),
            )?;
            started.recv_timeout(limit).unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let mut reply = runtime.block_on(async {
            // Exercise the writer queue after the brief append-dispatch
            // window has closed, with all four file jobs still blocked.
            timeout(limit, executor.wait_owner_projection())
                .await
                .expect("append dispatch stalled");
            let prompt = executor.prompt_publication("exec".into(), |store| {
                store.write(|tx| {
                    tx.execute(
                        "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                                VALUES (?,0,'user_message','peer prompt','now')",
                        [APPEND_LIMIT.to_string()],
                    )?;
                    Ok(())
                })
            });
            timeout(limit, prompt).await.expect("peer prompt stalled")?;
            let mut command = serde_json::json!({"protocol":{"major":1,"minor":17},"requestId":"before-reply",
                "projectId":"p","actorId":"owner","operation":"tasks.create","target":"p",
                "expectedVersion":"0","ownerEpoch":null,
                "payload":{"description":"Owner draft","checkout":{"kind":"main"}}});
            let receipt = timeout(
                limit,
                executor.create_owner_draft("p".into(), "owner".into(), command.clone()),
            )
            .await
            .expect("draft stalled")?;
            assert_eq!(receipt["outcome"], "recorded");
            // A tool event must wait for its own earlier message, but an
            // independent tool event needs none of the four append slots.
            for id in [0, APPEND_LIMIT] {
                executor
                    .write_display_async(&id.to_string(), move |tx| {
                        tx.execute(
                            "INSERT INTO host_updates
                             SELECT ?1,1,?2,'now' WHERE EXISTS (
                                SELECT 1 FROM host_transcript WHERE session_id=?1 AND seq=0)",
                            (
                                id.to_string(),
                                r#"{"sessionUpdate":"tool_call","toolCallId":"tool"}"#,
                            ),
                        )?;
                        Ok(())
                    })
                    .await?;
            }
            timeout(limit, async {
                loop {
                    let (count, session) = executor
                        .read(|db| {
                            Ok(db.query_row(
                                "SELECT count(*),min(session_id) FROM host_updates",
                                [],
                                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
                            )?)
                        })?
                        .await
                        .unwrap()?;
                    if count > 0 {
                        assert_eq!((count, session), (1, Some(APPEND_LIMIT.to_string())));
                        break;
                    }
                    tokio::time::sleep(APPEND_POLL).await;
                }
                Ok::<_, CoreError>(())
            })
            .await
            .expect("peer tool event stalled")?;
            // Acknowledged steering must still follow the earlier message
            // and tool on task 0. Wait for this specific barrier to dispatch.
            let reply = executor.write_steering_reply("0".into(), |tx| {
                Ok(tx.query_row(
                    "SELECT count(*) FROM host_updates WHERE session_id='0' AND seq=1",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })?;
            let ticket = executor.submitted();
            let deferred = executor.writer.deferred.as_ref().unwrap();
            timeout(limit, async {
                while deferred.lock().dispatched != ticket || !deferred.admission.is_open() {
                    tokio::time::sleep(APPEND_POLL).await;
                }
            })
            .await
            .expect("steering barrier did not open independent admission");
            command["requestId"] = "fifth".into();
            let create = || executor.create_owner_draft("p".into(), "owner".into(), command.clone());
            let receipt = timeout(limit, create()).await.expect("draft behind reply")?;
            assert_eq!(receipt["outcome"], "recorded");
            assert_eq!(timeout(limit, create()).await.unwrap()?, receipt);
            Ok::<_, CoreError>(reply)
        })?;
        assert!(matches!(
            reply.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let mut control = executor.write(|tx| {
            Ok(tx.query_row(
                "SELECT count(*),(SELECT count(*) FROM host_updates),
                 (SELECT count(*) FROM workspace_requests WHERE request_id='fifth')
                 FROM host_transcript",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )?)
        })?;
        assert!(matches!(
            control.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(locks);
        assert_eq!(reply.blocking_recv().unwrap()?, 1);
        assert_eq!(
            control.blocking_recv().unwrap()?,
            (APPEND_LIMIT as i64 + 1, 2, 1)
        );
        Ok(())
    }

    #[test]
    fn locked_live_stream_allows_peer_publication_and_keeps_ordered_fence() -> CoreResult<()> {
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, OpenOptionsExt},
            sync::mpsc,
        };
        let scratch = Scratch::new();
        let key = ProjectKey::new(scratch.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_workspace(key.clone())?;
        let project_root = key.checkout_root().to_string_lossy().into_owned();
        executor
            .write(move |tx| {
                for task in ["busy", "peer"] {
                    tx.execute(
                        "INSERT INTO tasks VALUES (?, ?, 'now')",
                        (task, &project_root),
                    )?;
                    tx.execute(
                        "INSERT INTO acp_host_sessions VALUES (?1,?2,?1,'{}','{}','[]','now',NULL)",
                        (task, &project_root),
                    )?;
                }
                Ok(())
            })?
            .blocking_recv()
            .unwrap()?;
        let dir = key.directory().join("history-jsonl");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let lock = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{}.jsonl", stream::name("busy"))))?;
        lock.lock()?;
        let (entered, started) = mpsc::channel();
        let submit = |session: &'static str, text: &'static str| {
            let entered = entered.clone();
            executor.write_live(
                session,
                "message".into(),
                move || {
                    entered.send(text).unwrap();
                    text.into()
                },
                move |db| {
                    let seq = db.query_row(
                        "SELECT coalesce(max(seq),-1)+1 FROM host_transcript WHERE session_id=?",
                        [session],
                        |row| row.get(0),
                    )?;
                    Ok(vec![LiveTarget {
                        session: session.into(),
                        seq,
                        message_id: "message".into(),
                    }])
                },
                |_| panic!("unexpected fallback"),
            )
        };
        let limit = Duration::from_secs(5);
        submit("busy", "first")?;
        assert_eq!(started.recv_timeout(limit).unwrap(), "first");
        submit("busy", "second")?;
        submit("peer", "independent")?;
        assert_eq!(started.recv_timeout(limit).unwrap(), "independent");
        let read = |db: &rusqlite::Connection| -> CoreResult<Vec<(String, String)>> {
            let mut rows = db.prepare(
                "SELECT session_id,seq,text FROM host_transcript ORDER BY session_id,seq",
            )?;
            let mut rows = rows.query([])?;
            let mut output = Vec::new();
            while let Some(row) = rows.next()? {
                let session: String = row.get(0)?;
                let body = journal::resolve(db, &session, row.get(1)?, "text", row.get(2)?)?;
                output.push((session, body));
            }
            Ok(output)
        };
        let start = Instant::now();
        loop {
            let rows = executor.read(read)?.blocking_recv().unwrap()?;
            if !rows.is_empty() {
                assert_eq!(rows, [("peer".into(), "independent".into())]);
                break;
            }
            assert!(
                start.elapsed() < limit,
                "peer index stalled behind busy stream"
            );
            std::thread::sleep(APPEND_POLL);
        }
        let mut fence = executor.write(move |tx| read(tx))?;
        submit("peer", "later")?;
        assert!(matches!(
            fence.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(lock);
        assert_eq!(
            fence.blocking_recv().unwrap()?,
            [
                ("busy".into(), "first".into()),
                ("busy".into(), "second".into()),
                ("peer".into(), "independent".into()),
            ]
        );
        let rows = executor
            .write(move |tx| read(tx))?
            .blocking_recv()
            .unwrap()?;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3], ("peer".into(), "later".into()));
        Ok(())
    }

    #[test]
    fn wire_limit_counts_escape_bytes_and_never_splits_utf8() -> CoreResult<()> {
        let body = "€☀️\n\r\t\0\u{8}\u{c}\\\"".repeat(9000);
        let mut read = String::new();
        wire_parts(&body, |part, size| {
            assert_eq!(size + 2, serde_json::to_string(part)?.len());
            assert!(size <= MAX_TEXT);
            read.push_str(part);
            Ok(())
        })?;
        assert_eq!(read, body);
        Ok(())
    }
}

//! Coordinate an independent file commit with the in-flight SQL transaction.
//! The caller can only enter after the writer identifies the affected task.
//! An unresolved owner or a project-wide mutation closes this window. A later
//! attempt to mutate a reserved task aborts that statement instead of racing
//! the already durable command.
use super::{CoreError, CoreResult, Deferred, Store, StoreExecutor};
use crate::store::owner_commands;
use rusqlite::functions::FunctionFlags;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

#[derive(Default)]
pub(in crate::store) struct Gate {
    open: AtomicBool,
    window: RwLock<Option<Window>>,
    closed: tokio::sync::Notify,
    drafts: Mutex<HashMap<String, tokio::sync::watch::Sender<()>>>,
}
#[derive(Default)]
struct Window {
    drafts_only: bool,
    touched: HashSet<String>,
    sealed: bool,
    claims: Mutex<HashSet<Option<String>>>,
    sequence: AtomicU64,
}

impl Gate {
    // Called at the draft's FIFO position, with the workspace scheduler lease.
    // If the shared file lock is busy, commit the request before waiting for
    // materialization. Later drafts may join, but no prompt or ordered command
    // can cross this boundary. The first request owns sequence number zero.
    pub(super) fn ordered_draft(
        &self,
        store: &Store,
        closing: &AtomicBool,
        job: super::Job,
    ) -> CoreResult<()> {
        use crate::store::locks::AccessLock;
        use std::time::Duration;
        let path = store.key().directory().join(".file-state.lock");
        let available = || match AccessLock::acquire(&path, false, true, Duration::ZERO) {
            Ok(_) => Ok(true),
            Err(error) if error.code() == "busy" => Ok(false),
            Err(error) => Err(error),
        };
        if store.file_state.is_none() {
            job(Ok(store));
            return Ok(());
        }
        // A successful lock probe cannot reserve the next Store transaction.
        // Persist first so contention starting at any point keeps the receipt.
        let published = std::cell::Cell::new(false);
        self.during_window(
            store,
            None,
            |window| {
                owner_commands::claimed(
                    store,
                    None,
                    0,
                    |s| {
                        job(Ok(s));
                        Ok(())
                    },
                    || published.set(true),
                )?;
                if !published.get() {
                    return Ok(());
                }
                window
                    .claims
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(None);
                window.sequence.store(1, Ordering::Relaxed);
                window.drafts_only = true;
                Ok(())
            },
            || {
                while published.get() && !available()? {
                    if closing.load(Ordering::Acquire) {
                        return Err(CoreError::Refused("storage_executor_closed"));
                    }
                    std::thread::sleep(super::DEFER_WINDOW);
                }
                Ok(())
            },
        )
    }

    // Called only for a standalone history batch once this task's last
    // dispatched row has settled. Any later rows still have display tickets,
    // which admit() checks before reserving a prompt.
    pub(super) fn history_settled(&self, task: &str) {
        let mut active = self.window.write().unwrap_or_else(|e| e.into_inner());
        if let Some(window) = active.as_mut() {
            window.touched.remove(task);
        }
    }

    // Keep the lock order used by admit(). Claims may have arrived after
    // dispatch of the first batch. No task can enter this batch behind its
    // own pending prompt or an earlier ordered operation.
    pub(super) fn take_history(
        &self,
        deferred: &Deferred,
        live: &super::live::Buffer,
        occupied: HashSet<String>,
        limit: usize,
    ) -> Vec<super::Pending> {
        let mut active = self.window.write().unwrap_or_else(|e| e.into_inner());
        let Some(window) = active.as_mut().filter(|w| !w.sealed) else {
            return Vec::new();
        };
        let mut state = deferred.lock();
        if state.closed {
            return Vec::new();
        }
        let before = state.ordered_tickets.front().copied().unwrap_or(u64::MAX);
        let before = state.pending.first().map_or(before, |p| before.min(p.0));
        let claims = window.claims.get_mut().unwrap_or_else(|e| e.into_inner());
        let mut selected = HashMap::<String, usize>::new();
        state.take_matching(before, |row| {
            let task = row.task.as_ref()?;
            if row.history.is_none()
                || !live.can_display(task)
                || claims.contains(&row.task)
                || occupied.contains(task)
            {
                return Some(false);
            }
            let display = matches!(
                row.history,
                Some(
                    super::history::Job::Display(..)
                        | super::history::Job::Prepared(..)
                        | super::history::Job::File(..)
                )
            );
            if let Some(remaining) = selected.get_mut(task) {
                if *remaining == 0 || !display {
                    return Some(false);
                }
                *remaining -= 1;
                return Some(true);
            }
            if selected.len() >= limit {
                return Some(false);
            }
            selected.insert(
                task.clone(),
                if display { super::DISPLAY_SLICE - 1 } else { 0 },
            );
            window.touched.insert(task.clone());
            Some(true)
        })
    }

    #[cfg(test)]
    pub(super) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub(super) fn registered(&self, id: &str) {
        self.drafts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_owned(), tokio::sync::watch::channel(()).0);
    }

    pub(super) fn install(self: &Arc<Self>, store: &Store) -> CoreResult<()> {
        let _access = store.access()?;
        let slot = store
            .connection
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        if let Some(db) = slot.as_ref() {
            return self.install_sql(db);
        }
        store
            .owner_gate
            .set(self.clone())
            .map_err(|_| CoreError::Refused("storage_unavailable"))
    }

    pub(in crate::store) fn install_sql(
        self: &Arc<Self>,
        db: &rusqlite::Connection,
    ) -> CoreResult<()> {
        let gate = self.clone();
        db.create_scalar_function(
            "cortex_owner_touch",
            1,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                if !gate.open.load(Ordering::Acquire) || crate::store::file_state::replaying() {
                    return Ok(0);
                }
                let mut active = gate.window.write().unwrap_or_else(|e| e.into_inner());
                let Some(window) = active.as_mut() else {
                    return Ok(0);
                };
                let task = ctx.get::<Option<String>>(0)?;
                let claims = window.claims.lock().unwrap_or_else(|e| e.into_inner());
                if (!claims.is_empty() && task.is_none())
                    || (task.is_some() && claims.contains(&task))
                {
                    return Err(rusqlite::Error::UserFunctionError(Box::new(
                        std::io::Error::other("owner_command_reserved"),
                    )));
                }
                if let Some(task) = task {
                    window.touched.insert(task);
                } else {
                    window.sealed = true;
                }
                Ok(0)
            },
        )?;
        let tables = db
            .prepare(
                "SELECT name,EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='task_id'),type='view'
            FROM main.sqlite_schema m WHERE
              (type='table' AND name NOT LIKE 'sqlite_%' AND name<>'history_roots')
              OR (type='view' AND name IN ('host_transcript','host_updates'))",
            )?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (table, has_task, view) in tables {
            if matches!(
                table.as_str(),
                "workspace_outbox" | "workspace_outbox_state"
            ) {
                continue;
            }
            let name = table.replace('"', "\"\"");
            // Claim the actual session owner, never the shared root pointer.
            let timing = if view { "INSTEAD OF" } else { "BEFORE" };
            for event in ["INSERT", "DELETE", "UPDATE"] {
                let key = |row: &str| {
                    match table.as_str() {
                    "tasks" => format!("{row}.id"),
                    "workspace_executions" => format!("{row}.runtime_task_id"),
                    "workspace_tasks" | "workspace_task_options" | "workspace_starts" => format!(
                        "(SELECT runtime_task_id FROM workspace_executions WHERE task_id={row}.task_id)"
                    ),
                    "host_transcript" | "host_updates" | "history_jsonl_progress" => format!(
                        "(SELECT coalesce(s.task_id,e.runtime_task_id) FROM acp_host_sessions s
                         LEFT JOIN workspace_executions e ON e.acp_session_id=s.session_id
                         WHERE s.session_id={row}.session_id AND (e.runtime_task_id IS NULL
                         OR s.task_id IS NULL OR e.runtime_task_id=s.task_id))"
                    ),
                    _ if has_task => format!("{row}.task_id"),
                    _ => "NULL".to_owned(),
                }
                };
                let mut body = String::new();
                if event != "INSERT" {
                    body.push_str(&format!("SELECT cortex_owner_touch({});", key("OLD")));
                }
                if event != "DELETE" {
                    body.push_str(&format!("SELECT cortex_owner_touch({});", key("NEW")));
                }
                let condition = if table == "workspace_projects" && event == "UPDATE" {
                    "WHEN OLD.project_id IS NOT NEW.project_id OR OLD.project_root IS NOT NEW.project_root
                     OR OLD.activated_by IS NOT NEW.activated_by OR OLD.activated_at IS NOT NEW.activated_at"
                } else {
                    ""
                };
                db.execute_batch(&format!("CREATE TEMP TRIGGER \"owner_claim_{name}_{event}\" {timing} {event} ON main.\"{name}\" {condition} BEGIN {body} END;"))?;
            }
        }
        Ok(())
    }

    pub(super) fn during<T>(
        &self,
        store: &Store,
        display: Option<HashSet<String>>,
        body: impl FnOnce() -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.during_window(store, display, |_| Ok(()), body)
    }

    fn during_window<T>(
        &self,
        store: &Store,
        display: Option<HashSet<String>>,
        prepare: impl FnOnce(&mut Window) -> CoreResult<()>,
        body: impl FnOnce() -> CoreResult<T>,
    ) -> CoreResult<T> {
        struct Close<'a>(&'a Gate);
        impl Drop for Close<'_> {
            fn drop(&mut self) {
                self.0.open.store(false, Ordering::Release);
                // A failed writer must not report a projection it never committed.
                self.0
                    .drafts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                self.0.closed.notify_waiters();
            }
        }
        let _close = Close(self);
        let mut active = self.window.write().unwrap_or_else(|e| e.into_inner());
        let window = active.insert(Window {
            touched: display.unwrap_or_default(),
            ..Window::default()
        });
        self.open.store(true, Ordering::Release);
        let prepared = prepare(window);
        drop(active);
        let result = prepared.and_then(|()| body());
        self.open.store(false, Ordering::Release);
        let window = self
            .window
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap();
        if result.is_ok()
            && !window
                .claims
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        {
            owner_commands::drain(store, |draft| {
                if let Some(ready) = self
                    .drafts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(draft)
                {
                    let _ = ready.send(());
                }
            })?;
        }
        result
    }
}

impl StoreExecutor {
    /// A separately persisted sprint link requires its own draft's SQL row.
    /// Established tasks and drafts from other admissions have no wait here.
    pub async fn wait_draft_projection(&self, draft: &str) -> CoreResult<()> {
        let pending = self.writer.deferred.as_ref().and_then(|deferred| {
            deferred
                .admission
                .drafts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(draft)
                .map(|ready| ready.subscribe())
        });
        if let Some(mut pending) = pending {
            pending
                .changed()
                .await
                .map_err(|_| CoreError::Refused("storage_executor_closed"))?;
        }
        Ok(())
    }

    /// Delay a follow-up until the current admission window closes. The
    /// caller still verifies the actual receipt on the ordered writer.
    pub async fn wait_owner_projection(&self) {
        if let Some(deferred) = &self.writer.deferred {
            let gate = &deferred.admission;
            let closed = gate.closed.notified();
            if gate.open.load(Ordering::Acquire) {
                closed.await;
            }
        }
    }
    // When the group finishes before this reader starts, return the unused
    // closure to the normal lane. Never invoke a domain callback twice.
    pub(super) async fn independent<T, F>(
        &self,
        execution: Option<String>,
        identity: &str,
        body: F,
    ) -> CoreResult<Result<T, F>>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> CoreResult<T> + Send + 'static,
    {
        let Some(deferred) = self
            .writer
            .deferred
            .as_ref()
            .filter(|d| self.writer.workspace && d.admission.open.load(Ordering::Acquire))
            .cloned()
        else {
            return Ok(Err(body));
        };
        let slot = self
            .writer
            .owner_space
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoreError::Refused("owner_queue_busy"))?;
        // A stream has one bounded FIFO reader lane for preflight, duplicate
        // detection and publication. Independent executions can proceed together.
        let index = crate::digest(identity.as_bytes()).as_bytes()[0] as usize % self.readers.len();
        let (send, recv) = tokio::sync::oneshot::channel();
        self.readers[index].submit(
            super::Work::Store(Box::new(move |store| {
                let _slot = slot;
                let _ = send.send(store.and_then(|store| admit(store, &deferred, execution, body)));
            })),
            false,
        )?;
        recv.await
            .map_err(|_| CoreError::Refused("storage_executor_closed"))?
    }
}

fn admit<T, F: FnOnce(&Store) -> CoreResult<T>>(
    store: &Store,
    deferred: &Deferred,
    execution: Option<String>,
    body: F,
) -> CoreResult<Result<T, F>> {
    let gate = &deferred.admission;
    let active = gate.window.read().unwrap_or_else(|e| e.into_inner());
    let Some(window) = active.as_ref().filter(|w| {
        !w.sealed
            && gate.open.load(Ordering::Acquire)
            && if w.drafts_only {
                execution.is_none()
            } else {
                !w.touched.is_empty()
            }
    }) else {
        return Ok(Err(body));
    };
    let _access = store.access()?;
    let task = if let Some(execution) = execution {
        let Some(task) = store.prompt_target(&execution)? else {
            return Ok(Err(body));
        };
        if window.touched.contains(&task) {
            return Ok(Err(body));
        }
        Some(task)
    } else {
        None
    };
    {
        let mut state = deferred.lock();
        if state.closed
            || state.ordered != state.dispatched
            || !state.pending.is_empty()
            || task.as_ref().is_some_and(|id| {
                state
                    .displays
                    .iter()
                    .any(|q| q[0].2.task.as_ref() == Some(id))
            })
        {
            return Ok(Err(body));
        }
        state.ticket += 1;
        state.display_tail.clear();
    }
    let order = window.sequence.fetch_add(1, Ordering::Relaxed);
    if order >= 128 {
        return Err(CoreError::Refused("owner_queue_busy"));
    }
    owner_commands::claimed(store, task.clone(), order, body, || {
        window
            .claims
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task);
    })
    .map(Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn history_lookahead_stops_at_first_control_and_preserves_prompt_claims() {
        let deferred = Deferred::default();
        let gate = &deferred.admission;
        let window = Window::default();
        window.claims.lock().unwrap().insert(Some("prompt".into()));
        *gate.window.write().unwrap() = Some(window);
        {
            let mut state = deferred.lock();
            for task in [
                "busy", "prompt", "peer", "peer", "control", "later", "control",
            ] {
                if task == "control" {
                    state.ticket += 1;
                    let ticket = state.ticket;
                    state.ordered = ticket;
                    state.ordered_tickets.push_back(ticket);
                    continue;
                }
                state.push(Instant::now(), Box::new(|_| unreachable!()));
                let row = &mut state.pending.last_mut().unwrap().2;
                row.task = Some(task.into());
                row.history = Some(super::super::history::Job::Acknowledged(Box::new(
                    |_, _, _| unreachable!(),
                )));
                state.split_display();
            }
        }
        let live = super::super::live::Buffer::default();
        let take = || gate.take_history(&deferred, &live, HashSet::from(["busy".into()]), 3);
        for _ in 0..2 {
            let rows = take();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].task.as_deref(), Some("peer"));
        }
        assert!(take().is_empty());
        assert_eq!(deferred.lock().len(), 3);
    }
}

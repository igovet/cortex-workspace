//! The owner's optional technical question timeout. The setting lives in the
//! Workspace-owned `defaults.json` (`technical_question_timeout_minutes`); the
//! deadline itself is recorded in the project store by the core, so a restart
//! keeps it. This loop only supplies the setting and the clock.
use super::*;
use cortex_core::lifecycle::waits::technical_timeout::{self, Sweep};
use cortex_core::{CoreError, CoreResult};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

const MAX_DEFAULTS: u64 = 4 * 1024 * 1024;
/// The key of the setting in the Workspace defaults file.
pub(crate) const KEY: &str = "technical_question_timeout_minutes";

/// The configured minutes, or `None` when the setting is off, absent or invalid.
/// An unreadable or unsafe file reads as off: nothing is ever applied on doubt.
pub(crate) fn configured_minutes(state: &Path) -> Option<u64> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(state.join("defaults.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::getuid() }
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > MAX_DEFAULTS
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_DEFAULTS + 1).read_to_end(&mut bytes).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get(KEY)?
        .as_u64()
        .filter(|m| (1..=technical_timeout::MAX_MINUTES).contains(m))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// How often the setting file's modification time is looked at (a stat, no store read).
const SETTING_POLL: Duration = Duration::from_secs(30);
/// The rare pass over every project for a lost wake.
const SAFETY: Duration = Duration::from_secs(300);

fn setting_stamp(state: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(state.join("defaults.json")).ok()?;
    Some((meta.mtime(), meta.mtime_nsec()))
}

impl Service {
    /// Arms and applies the question timeout without polling the stores. A project is
    /// visited when one of its task events arrives (a question may have opened), when
    /// the recorded deadline of its earliest waiting question passes, when the setting
    /// file changes, at service start and on a rare safety pass. Projects with no open
    /// technical question owe nothing and set no timer.
    pub(crate) async fn technical_question_timeouts(self: Arc<Self>) {
        use std::collections::{BTreeMap, BTreeSet};
        use tokio::time::Instant;
        let mut shutdown = self.shutdown.subscribe();
        let mut events = self.events.subscribe();
        let mut dirty: BTreeSet<String> = BTreeSet::new();
        let mut deadlines: BTreeMap<String, Instant> = BTreeMap::new();
        let mut all = true;
        let mut stamp = setting_stamp(&self.config.state_dir);
        let mut safety = Instant::now() + SAFETY;
        let mut poll = Instant::now() + SETTING_POLL;
        while !*shutdown.borrow_and_update() {
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            if let Some(minutes) = configured_minutes(&self.config.state_dir) {
                let native: Vec<(String, Arc<native_runtime::Runtime>)> = self
                    .state
                    .lock()
                    .await
                    .native
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let now = Instant::now();
                deadlines.retain(|p, _| native.iter().any(|(id, _)| id == p));
                for (project, runtime) in native {
                    let expired = deadlines.get(&project).is_some_and(|at| *at <= now);
                    if !(all || expired || dirty.contains(&project)) {
                        continue;
                    }
                    dirty.remove(&project);
                    deadlines.remove(&project);
                    if let Ok((decided, next)) = visit(&runtime, minutes, now_ms()).await {
                        if decided {
                            runtime.wake.notify_waiters();
                            let _ = self
                                .events
                                .send(json!({"type":"invalidation","projectId":project}));
                        }
                        if let Some(deadline_ms) = next {
                            let wait = (deadline_ms - now_ms()).max(0) as u64;
                            deadlines.insert(
                                project,
                                Instant::now() + Duration::from_millis(wait.saturating_add(50)),
                            );
                        }
                    }
                }
            } else {
                deadlines.clear();
                dirty.clear();
            }
            all = false;
            let wake = deadlines
                .values()
                .copied()
                .min()
                .map_or(safety.min(poll), |d| d.min(safety).min(poll));
            tokio::select! {
                _ = shutdown.changed() => {},
                event = events.recv() => match event {
                    Ok(event) => {
                        if let Some(project) = crate::native_driver::sprints::task_event(&event) {
                            dirty.insert(project.to_owned());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => all = true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tokio::time::sleep(SAFETY).await
                    }
                },
                _ = tokio::time::sleep_until(wake) => {
                    let now = Instant::now();
                    if now >= poll {
                        poll = now + SETTING_POLL;
                        let current = setting_stamp(&self.config.state_dir);
                        if current != stamp {
                            stamp = current;
                            all = true;
                        }
                    }
                    if now >= safety {
                        safety = now + SAFETY;
                        all = true;
                    }
                }
            }
        }
    }
}

/// One project's pass: whether the runtime decided at least one question, and the
/// recorded deadline (milliseconds since the epoch) of the earliest still waiting.
pub(crate) async fn visit(
    runtime: &native_runtime::Runtime,
    minutes: u64,
    at_ms: i64,
) -> CoreResult<(bool, Option<i64>)> {
    let executor = &runtime.host.executor;
    let tasks = executor
        .read(|db| technical_timeout::tasks_with_pending(db))?
        .await
        .map_err(|_| CoreError::Refused("technical_timeout_unavailable"))??;
    let mut decided = false;
    let mut next: Option<i64> = None;
    for task in tasks {
        let result = executor
            .write(move |db| technical_timeout::sweep_tx(db, &task, Some(minutes), at_ms))?
            .await
            .map_err(|_| CoreError::Refused("technical_timeout_unavailable"))?;
        match result {
            Ok(Sweep::Decided(_)) => decided = true,
            Ok(Sweep::Waiting { deadline_ms }) => {
                next = Some(next.map_or(deadline_ms, |n| n.min(deadline_ms)))
            }
            // A task that cannot take the answer now is looked at again shortly.
            Err(_) => {
                let retry = at_ms.saturating_add(15_000);
                next = Some(next.map_or(retry, |n| n.min(retry)))
            }
            Ok(Sweep::Idle) => {}
        }
    }
    Ok((decided, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn state(contents: &str) -> Dir {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cortex-technical-timeout-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("defaults.json");
        std::fs::write(&file, contents).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        Dir(dir)
    }

    #[test]
    fn the_setting_is_off_unless_a_whole_number_of_minutes_is_stored() {
        assert_eq!(configured_minutes(&state("{}").0), None);
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":null}"#).0),
            None
        );
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":0}"#).0),
            None
        );
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":1.5}"#).0),
            None
        );
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":"9"}"#).0),
            None
        );
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":99999}"#).0),
            None
        );
        assert_eq!(
            configured_minutes(&state(r#"{"technical_question_timeout_minutes":30}"#).0),
            Some(30)
        );
    }
}

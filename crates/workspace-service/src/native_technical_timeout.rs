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

const TICK: Duration = Duration::from_secs(15);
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

impl Service {
    /// Visits every native project every few seconds while a timeout is set.
    pub(crate) async fn technical_question_timeouts(self: Arc<Self>) {
        let mut shutdown = self.shutdown.subscribe();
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
                for (project, runtime) in native {
                    if let Ok(true) = visit(&runtime, minutes, now_ms()).await {
                        runtime.wake.notify_waiters();
                        let _ = self
                            .events
                            .send(json!({"type":"invalidation","projectId":project}));
                    }
                }
            }
            tokio::select! {
                _ = shutdown.changed() => {},
                _ = tokio::time::sleep(TICK) => {},
            }
        }
    }
}

/// One project's pass. True when the runtime decided at least one question.
pub(crate) async fn visit(
    runtime: &native_runtime::Runtime,
    minutes: u64,
    at_ms: i64,
) -> CoreResult<bool> {
    let executor = &runtime.host.executor;
    let tasks = executor
        .read(|db| technical_timeout::tasks_with_pending(db))?
        .await
        .map_err(|_| CoreError::Refused("technical_timeout_unavailable"))??;
    let mut decided = false;
    for task in tasks {
        let result = executor
            .write(move |db| technical_timeout::sweep_tx(db, &task, Some(minutes), at_ms))?
            .await
            .map_err(|_| CoreError::Refused("technical_timeout_unavailable"))?;
        // A task that cannot take the answer now is looked at again on the next tick.
        decided |= matches!(result, Ok(Sweep::Decided(_)));
    }
    Ok(decided)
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
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":null}"#).0), None);
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":0}"#).0), None);
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":1.5}"#).0), None);
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":"9"}"#).0), None);
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":99999}"#).0), None);
        assert_eq!(configured_minutes(&state(r#"{"technical_question_timeout_minutes":30}"#).0), Some(30));
    }
}

//! The runtime-owned prober of parked external-job watches. A node that asked for a watch
//! (`external_job_wait` with `watch`) holds no engine session; this pass reads its status
//! file from the checkout the watch recorded, with the same artifact reader the
//! session-bound prober uses, and records the observation with the time of the source's
//! newest record. Only a terminal record, a changed status, a stale status source or the
//! safety deadline wakes the node
//! (`cortex_core::lifecycle::waits::external_job_watch`). Its due times come from the
//! store, so a restarted service finds the same schedule.
use super::*;
use crate::external_job_artifact::{self, Observation};
use cortex_core::lifecycle::waits::{self, external_job_watch};
use std::time::Duration;

fn clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// One bounded read of the status file, mapped to the wait's observation states, with the
/// time of the source's newest record (its own timestamp, or the file's modification time).
pub(super) async fn read_status(
    root: String,
    path: String,
    run: String,
    deadline_ms: i64,
    bind_checkout: bool,
) -> (
    &'static str,
    Option<&'static str>,
    Option<i64>,
    Option<(u32, String)>,
) {
    let budget = Duration::from_millis((deadline_ms - clock_ms()).clamp(1, 3_000) as u64);
    let bind_until = bind_checkout.then(|| std::time::Instant::now() + budget);
    let observation = tokio::time::timeout(
        budget,
        tokio::task::spawn_blocking(move || {
            external_job_artifact::observe_timed(
                std::path::Path::new(&root),
                &path,
                &run,
                bind_until,
            )
        }),
    )
    .await;
    let Ok(Ok((observation, source, file))) = observation else {
        return ("error", Some("external_job_probe_unavailable"), None, None);
    };
    let (state, reason) = match observation {
        Observation::Pending(reason) => ("pending", Some(reason)),
        Observation::Running => ("running", None),
        Observation::Success => ("success", None),
        Observation::Failure => ("failure", None),
        Observation::Error(reason) => ("error", Some(reason)),
    };
    (state, reason, source, file)
}

impl Runtime {
    /// Probes this task's due watches; returns seconds until the next probe is owed.
    pub(super) async fn probe_job_watches(
        self: &Arc<Self>,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<Option<i64>> {
        if *self.stop.borrow() {
            return Ok(None);
        }
        let t = task.to_owned();
        let (stale, (due, next)) = self
            .host
            .executor
            .read(move |db| {
                Ok((
                    external_job_watch::has_stale(db, &t)?,
                    external_job_watch::due_probes(db, &t, clock_ms())?,
                ))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        if stale {
            let (t, o) = (task.to_owned(), owner.clone());
            self.host
                .executor
                .write(move |db| {
                    cortex_core::ownership::check_tx(db, &t, &o)?;
                    external_job_watch::retire_stale_tx(db, &t)
                })?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
        }
        let mut woke = false;
        for wait in due {
            let field = |name: &str| wait[name].as_str().map(str::to_owned);
            let (Some(root), Some(path), Some(run), Some(wait_id), Some(assignment)) = (
                field("probe_root"),
                wait["job"]["path"].as_str().map(str::to_owned),
                wait["job"]["run_id"].as_str().map(str::to_owned),
                field("wait_id"),
                field("assignment_ref"),
            ) else {
                continue;
            };
            let deadline = wait["deadline_ms"].as_i64().unwrap_or(i64::MAX);
            let now = clock_ms();
            let bind_checkout = wait["checkout_checkpoint"]["version"] == 3;
            let (state, reason, source, file) = if now >= deadline && !bind_checkout {
                ("deadline", Some("external_job_deadline"), None, None)
            } else {
                // A deadline still wins in Core. A final bounded read can
                // witness just the changed status file in an isolated copy.
                let until = if now >= deadline {
                    now.saturating_add(3_000)
                } else {
                    deadline
                };
                read_status(root, path, run, until, bind_checkout).await
            };
            let probe = waits::external_job_probe_version(&wait)?;
            let (t, o) = (task.to_owned(), owner.clone());
            let observed = self
                .host
                .executor
                .write(move |db| {
                    cortex_core::ownership::check_tx(db, &t, &o)?;
                    waits::observe_external_job_probe_tx(
                        db,
                        &t,
                        &assignment,
                        &wait_id,
                        probe,
                        state,
                        reason,
                        source,
                        file,
                    )
                })?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            woke |= observed.is_some_and(|wait| wait["status"] == "woken");
        }
        if woke {
            // The node is released: the driver claims it for a fresh attempt now.
            self.wake.notify_waiters();
        }
        let t = task.to_owned();
        let next = self
            .host
            .executor
            .read(move |db| Ok(external_job_watch::due_probes(db, &t, clock_ms())?.1))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??
            .or(next);
        Ok(next.map(|at| ((at - clock_ms()).max(0) / 1_000).max(1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_runtime_prober_reads_the_recorded_checkout_status() {
        let root = std::env::temp_dir().join(format!("job-watch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let read = |deadline: i64| {
            read_status(
                root.to_string_lossy().into_owned(),
                "status.json".into(),
                "run-1".into(),
                deadline,
                true,
            )
        };
        let far = clock_ms() + 600_000;
        assert_eq!(
            read(far).await,
            ("pending", Some("external_job_artifact_missing"), None, None)
        );
        for (body, expected) in [
            (r#"{"run_id":"run-1","status":"running"}"#, "running"),
            (r#"{"run_id":"run-1","status":"success"}"#, "success"),
            (r#"{"run_id":"run-1","status":"failure"}"#, "failure"),
        ] {
            std::fs::write(root.join("status.json"), body).unwrap();
            let (state, _, _, file) = read(far).await;
            assert_eq!(state, expected);
            assert!(file.is_some());
        }
        std::fs::write(
            root.join("status.json"),
            r#"{"run_id":"other","status":"running"}"#,
        )
        .unwrap();
        assert_eq!(read(far).await.0, "pending");
        // The source time is the record's own timestamp when it has one, else the mtime.
        std::fs::write(
            root.join("status.json"),
            r#"{"run_id":"run-1","status":"running","ts":"2026-12-11T14:48:18Z"}"#,
        )
        .unwrap();
        let stamped = 1_797_000_498_000; // 2026-12-11T14:48:18Z
        let (state, reason, time, _) = read(far).await;
        assert_eq!((state, reason, time), ("running", None, Some(stamped)));
        std::fs::write(
            root.join("status.json"),
            r#"{"run_id":"run-1","status":"running"}"#,
        )
        .unwrap();
        let (_, _, modified, _) = read(far).await;
        assert!((clock_ms() - modified.unwrap()).abs() < 60_000);
        let _ = std::fs::remove_dir_all(&root);
    }
}

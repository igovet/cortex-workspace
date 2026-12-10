//! The liveness invariant at run time: an active task has a live driver, or a recorded
//! wait with a concrete waker. A task that has neither is found here and handed to its
//! coordinator through the ordinary technical stop and continuation. The decision and
//! its backoff are read from the store (`cortex_core::lifecycle::liveness`), so a
//! restarted service finds the same violation and repeats nothing it already recorded.
use super::*;
use cortex_core::lifecycle::liveness;
use std::time::Duration;

/// How often every project is looked at without any wake.
pub(crate) const LIVENESS_TICK: Duration = Duration::from_secs(15);

impl Runtime {
    /// One pass over this project's active tasks. Returns how many tasks were recovered.
    /// A task with a live driver, a pull driver, an archive fence or a recorded wait is
    /// never touched; one task's failure never stops the others.
    pub(crate) async fn liveness_sweep(self: &Arc<Self>) -> CoreResult<usize> {
        if *self.stop.borrow() {
            return Ok(0);
        }
        let tasks = self
            .host
            .executor
            .read(|db| {
                Ok(db
                    .prepare(
                        "SELECT t.task_id,o.owner_ref,o.epoch FROM runtime_tasks t
                         JOIN task_owners o USING(task_id)
                         WHERE t.state IN ('EXECUTING','REVIEWING','VERIFYING','RECONCILING')
                         ORDER BY t.rowid",
                    )?
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            OwnerEpoch {
                                owner: r.get(1)?,
                                epoch: r.get(2)?,
                            },
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let mut recovered = 0;
        for (task, owner) in tasks {
            match self.recover_if_idle(&task, owner).await {
                Ok(true) => recovered += 1,
                Ok(false) => {}
                Err(error) => eprintln!(
                    "workspace-service: liveness check of a task did not settle ({})",
                    error.code()
                ),
            }
        }
        Ok(recovered)
    }

    async fn recover_if_idle(self: &Arc<Self>, task: &str, owner: OwnerEpoch) -> CoreResult<bool> {
        if self.driven(task).await || self.pull_drivers.lock().await.contains(task) {
            return Ok(false);
        }
        if self.archive_fenced(task, true).await? {
            return Ok(false);
        }
        // The same serial lane as every other background control; never wait on it
        // while shutdown holds it.
        let Some(serial) = self.background_control().await else {
            return Ok(false);
        };
        // A driver can be installed while the lane was awaited.
        if self.driven(task).await {
            return Ok(false);
        }
        let (t, now) = (task.to_owned(), unix_seconds());
        let recovery = self
            .host
            .executor
            .write(move |db| {
                cortex_core::ownership::check_tx(db, &t, &owner)?;
                liveness::recover_tx(db, &t, now)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        drop(serial);
        let Some(recovery) = recovery else {
            return Ok(false);
        };
        eprintln!(
            "workspace-service: task has no live attempt ({}), attempt {}: the coordinator takes over",
            recovery["reason"].as_str().unwrap_or("unknown"),
            recovery["attempt"]
        );
        // The technical stop is owed a coordinator continuation: launch it now, not on
        // some later wake. Its own backoff (`follow_continuation`) spaces failed starts.
        if recovery["stop_refused"].is_null() {
            self.follow_continuation(task.to_owned()).await;
        }
        Ok(true)
    }
}

impl crate::Service {
    /// Looks at every open project every `LIVENESS_TICK`, for active tasks that have
    /// neither a live attempt nor a recorded wait.
    pub(crate) async fn native_liveness(self: Arc<Self>) {
        let mut shutdown = self.shutdown.subscribe();
        while !*shutdown.borrow_and_update() {
            let native: Vec<Arc<Runtime>> =
                self.state.lock().await.native.values().cloned().collect();
            for runtime in native {
                let _ = runtime.liveness_sweep().await;
            }
            tokio::select! {
                _ = shutdown.changed() => (),
                _ = tokio::time::sleep(LIVENESS_TICK) => (),
            }
        }
    }
}

//! The liveness invariant at run time: an active task has a live driver, or a recorded
//! wait with a concrete waker. A task that has neither is found here and handed to its
//! coordinator through the ordinary technical stop and continuation. The decision and
//! its backoff are read from the store (`cortex_core::lifecycle::liveness`), so a
//! restarted service finds the same violation and repeats nothing it already recorded.
use super::*;
use cortex_core::lifecycle::liveness;
use std::time::Duration;

/// The safety pass over every project, for a wake that was lost. Nothing else polls.
pub(crate) const LIVENESS_SAFETY: Duration = Duration::from_secs(300);
/// The least gap between two looks at one project that events keep asking for.
pub(crate) const LIVENESS_FLOOR: Duration = Duration::from_secs(2);

static NUDGE: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
fn nudge_signal() -> &'static tokio::sync::Notify {
    NUDGE.get_or_init(tokio::sync::Notify::new)
}
/// A driver ended or aborted: every project is looked at once.
pub(crate) fn liveness_nudge() {
    nudge_signal().notify_one();
}

impl Runtime {
    /// One pass over this project's active tasks. Returns how many tasks were recovered.
    #[cfg(test)]
    pub(crate) async fn liveness_sweep(self: &Arc<Self>) -> CoreResult<usize> {
        Ok(self.liveness_pass().await?.0)
    }

    /// One pass: the number of tasks recovered, and when the next look is owed (the
    /// nearest recovery that is not yet due). A project with no active task reads one
    /// indexed state lookup and owes nothing. A task with a live driver, a pull driver,
    /// an archive fence or a recorded wait is never touched; one task's failure never
    /// stops the others. Every read runs on the reader pool; only a due recovery takes
    /// the writer lane.
    pub(crate) async fn liveness_pass(self: &Arc<Self>) -> CoreResult<(usize, Option<Duration>)> {
        if *self.stop.borrow() {
            return Ok((0, None));
        }
        let tasks = self
            .host
            .executor
            .read(|db| {
                Ok(db
                    .prepare(liveness::ACTIVE_TASKS_SQL)?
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
        let mut next: Option<i64> = None;
        for (task, owner) in tasks {
            // A parked external-job watch is probed by the runtime itself, driven or not.
            match self.probe_job_watches(&task, &owner).await {
                Ok(Some(wait)) => next = Some(next.map_or(wait, |n| n.min(wait))),
                Ok(None) => {}
                Err(error) => eprintln!(
                    "workspace-service: external-job watch probe did not settle ({})",
                    error.code()
                ),
            }
            // The scheduling watchdog looks at driven and driverless tasks alike.
            match self.scheduling_watchdog(&task, &owner).await {
                Ok(Some(wait)) => next = Some(next.map_or(wait, |n| n.min(wait))),
                Ok(None) => {}
                Err(error) => eprintln!(
                    "workspace-service: scheduling watchdog look at a task did not settle ({})",
                    error.code()
                ),
            }
            // An interrupted turn never waits for the owner.
            match self.continue_interrupted(&task, &owner).await {
                Ok(Some(wait)) => next = Some(next.map_or(wait, |n| n.min(wait))),
                Ok(None) => {}
                Err(error) => eprintln!(
                    "workspace-service: continuing an interrupted turn did not settle ({})",
                    error.code()
                ),
            }
            if self.driven(&task).await || self.pull_drivers.lock().await.contains(&task) {
                continue;
            }
            // The stall guard behind the liveness recovery: no driver, nothing
            // recorded for the threshold and no question shown is a dead end.
            let (t, now) = (task.clone(), unix_seconds());
            let threshold = cortex_core::lifecycle::stall::threshold_secs();
            let stalled = self
                .host
                .executor
                .read(move |db| cortex_core::lifecycle::stall::stalled(db, &t, now, threshold))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))
                .and_then(|r| r)
                .unwrap_or(false);
            let dependency = {
                let t = task.clone();
                self.host
                    .executor
                    .read(move |db| {
                        cortex_core::lifecycle::waits::dependency::decision_stalled(db, &t)
                    })?
                    .await
                    .map_err(|_| CoreError::Refused("native_host_closed"))
                    .and_then(|r| r)
                    .unwrap_or(false)
            };
            if stalled || dependency {
                let (t, o) = (task.clone(), owner.clone());
                let swept = self.host.executor.write(move |db| {
                    cortex_core::ownership::check_tx(db, &t, &o)?;
                    cortex_core::lifecycle::stall::sweep_tx(db, &t, now, threshold)
                });
                match swept {
                    Ok(receiver) => {
                        if let Err(error) = receiver
                            .await
                            .map_err(|_| CoreError::Refused("native_host_closed"))
                            .and_then(|r| r)
                        {
                            eprintln!(
                                "workspace-service: stall check did not settle ({})",
                                error.code()
                            );
                        }
                    }
                    Err(error) if error.code() == "busy" => {}
                    Err(error) => eprintln!(
                        "workspace-service: stall check did not settle ({})",
                        error.code()
                    ),
                }
            }
            let (t, now) = (task.clone(), unix_seconds());
            let wait = self
                .host
                .executor
                .read(move |db| liveness::next_due(db, &t, now))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            let Some(wait) = wait else { continue };
            if wait > 0 {
                next = Some(next.map_or(wait, |n| n.min(wait)));
                continue;
            }
            match self.recover_if_idle(&task, owner).await {
                Ok(true) => {
                    recovered += 1;
                    // Its backoff is recorded: look again when the next gap ends.
                    let (t, now) = (task.clone(), unix_seconds());
                    let again = self
                        .host
                        .executor
                        .read(move |db| liveness::next_due(db, &t, now))?
                        .await;
                    if let Ok(Ok(Some(wait))) = again {
                        next = Some(next.map_or(wait, |n| n.min(wait)));
                    }
                }
                Ok(false) => {}
                Err(error) => eprintln!(
                    "workspace-service: liveness check of a task did not settle ({})",
                    error.code()
                ),
            }
        }
        Ok((
            recovered,
            next.map(|s| Duration::from_secs(s.max(1) as u64)),
        ))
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
        if self.driven(task).await
            || self.busy(task).await
            || self.archive_fenced(task, true).await?
        {
            return Ok(false);
        }
        let (t, now) = (task.to_owned(), unix_seconds());
        let checked_owner = owner.clone();
        let recovery = self
            .host
            .executor
            .write(move |db| {
                cortex_core::ownership::check_tx(db, &t, &checked_owner)?;
                liveness::recover_tx(db, &t, now)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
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
        match recovery["action"].as_str() {
            Some("resume_driver") => self.resume_task(task.to_owned(), owner).await?,
            Some("continue") => {
                let route = self.coordinator_route(task, None).await?;
                self.continue_automatically(
                    task.to_owned(),
                    owner,
                    "Continue from the retained task state.".to_owned(),
                    route,
                )
                .await?;
            }
            _ if recovery["stop_refused"].is_null() => {
                drop(serial);
                self.follow_continuation(task.to_owned()).await;
            }
            _ => {}
        }
        Ok(true)
    }
}

impl crate::Service {
    /// Looks at a project when its tasks change (a runtime task event), when a driver
    /// ends, when a recorded backoff ends, and on a rare safety pass. An idle project
    /// is never polled.
    pub(crate) async fn native_liveness(self: Arc<Self>) {
        use std::collections::{BTreeMap, BTreeSet};
        use tokio::time::Instant;
        let mut shutdown = self.shutdown.subscribe();
        let mut events = self.events.subscribe();
        let mut dirty: BTreeSet<String> = BTreeSet::new();
        let mut deadlines: BTreeMap<String, Instant> = BTreeMap::new();
        let mut last: BTreeMap<String, Instant> = BTreeMap::new();
        let mut all = true;
        let mut safety = Instant::now() + LIVENESS_SAFETY;
        // A stop ends the pass loop at entry, not when the stop has settled: no
        // recovery or dispatch starts while the runtimes drain.
        while !*shutdown.borrow_and_update()
            && !self.stopping.load(std::sync::atomic::Ordering::SeqCst)
        {
            let native: Vec<(String, Arc<Runtime>)> = self
                .state
                .lock()
                .await
                .native
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let now = Instant::now();
            deadlines.retain(|p, _| native.iter().any(|(id, _)| id == p));
            for (project, runtime) in &native {
                let expired = deadlines.get(project).is_some_and(|at| *at <= now);
                if !(all || expired || dirty.contains(project)) {
                    continue;
                }
                if !all && !expired {
                    if let Some(at) = last.get(project).filter(|at| now < **at + LIVENESS_FLOOR) {
                        deadlines.insert(project.clone(), *at + LIVENESS_FLOOR);
                        continue;
                    }
                }
                dirty.remove(project);
                deadlines.remove(project);
                last.insert(project.clone(), now);
                if let Ok((_, Some(wait))) = runtime.liveness_pass().await {
                    deadlines.insert(project.clone(), Instant::now() + wait);
                }
            }
            all = false;
            let wake = deadlines
                .values()
                .copied()
                .min()
                .map_or(safety, |d| d.min(safety));
            tokio::select! {
                _ = shutdown.changed() => (),
                _ = nudge_signal().notified() => all = true,
                event = events.recv() => match event {
                    Ok(event) => if let Some(project) = crate::native_driver::sprints::task_event(&event) {
                        dirty.insert(project.to_owned());
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => all = true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tokio::time::sleep(LIVENESS_SAFETY).await
                    }
                },
                _ = tokio::time::sleep_until(wake) => {
                    if Instant::now() >= safety {
                        all = true;
                        safety = Instant::now() + LIVENESS_SAFETY;
                    }
                }
            }
        }
    }
}

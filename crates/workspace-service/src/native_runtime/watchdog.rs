//! The per-task scheduling watchdog at run time. A PLANNING, EXECUTING, REVIEWING or
//! VERIFYING task that runs no turn and no command in this process, waits on nothing the
//! store names (`cortex_core::lifecycle::scheduling_watchdog`) and recorded nothing for
//! three minutes missed its wake. The watchdog re-runs the existing scheduling decision:
//! an installed driver is woken first (it re-reads the step); a driver that a wake did not
//! move is cancelled and the task resumed through the ordinary resume path; a task with no
//! driver is resumed. Each firing records `TASK_SCHEDULING_WATCHDOG`.
use super::*;
use cortex_core::lifecycle::{liveness, scheduling_watchdog as watchdog};

/// How long a cancelled driver gets to end before the watchdog leaves it alone.
const DRIVER_RELEASE: Duration = Duration::from_secs(30);

/// One turn of this runtime in flight for a task, from before its engine start until
/// the turn ends (or its future is dropped).
pub(super) struct LiveTurn<'a> {
    runtime: &'a Runtime,
    task: String,
}

impl Drop for LiveTurn<'_> {
    fn drop(&mut self) {
        let mut turns = self
            .runtime
            .live_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = turns.get_mut(&self.task) {
            *count -= 1;
            if *count == 0 {
                turns.remove(&self.task);
            }
        }
    }
}

impl Runtime {
    pub(super) fn live_turn(&self, task: &str) -> LiveTurn<'_> {
        *self
            .live_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(task.to_owned())
            .or_default() += 1;
        LiveTurn {
            runtime: self,
            task: task.to_owned(),
        }
    }

    /// Whether this process runs anything for the task right now: a turn (including its
    /// engine-start and command-admission waits), a supervised command or the task's
    /// runtime verification.
    pub(super) async fn busy(&self, task: &str) -> bool {
        if self
            .live_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(task)
        {
            return true;
        }
        if self
            .host
            .verification_running
            .lock()
            .map_or(true, |running| running.contains(task))
        {
            return true;
        }
        self.host
            .commands
            .lock()
            .await
            .values()
            .any(|command| command.task == task && !*command.done.borrow())
    }

    /// One watchdog look at a task. Returns seconds until the next look is owed, if any.
    pub(super) async fn scheduling_watchdog(
        self: &Arc<Self>,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<Option<i64>> {
        if *self.stop.borrow() || self.pull_drivers.lock().await.contains(task) {
            return Ok(None);
        }
        let (t, now) = (task.to_owned(), unix_seconds());
        let (next_wait, report) = self
            .host
            .executor
            .read(move |db| watchdog::wait_recheck(db, &t, now))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        if report && !self.archive_fenced(task, true).await? {
            let (t, o) = (task.to_owned(), owner.clone());
            self.host
                .executor
                .write(move |db| {
                    cortex_core::ownership::check_tx(db, &t, &o)?;
                    watchdog::record_wait_tx(db, &t, now)
                })?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
        }
        let next_schedule = self.scheduling_check(task, owner).await?;
        Ok(next_wait.into_iter().chain(next_schedule).min())
    }

    async fn scheduling_check(
        self: &Arc<Self>,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<Option<i64>> {
        let (t, now) = (task.to_owned(), unix_seconds());
        let check = self
            .host
            .executor
            .read(move |db| watchdog::check(db, &t, now))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        match check {
            watchdog::Check::Quiet(_) => return Ok(None),
            watchdog::Check::NotBefore(wait) => return Ok(Some(wait)),
            watchdog::Check::Due { .. } => {}
        }
        if self.busy(task).await {
            return Ok(Some(watchdog::IDLE_SECS));
        }
        if self.archive_fenced(task, true).await? {
            return Ok(None);
        }
        let driven = self.driven(task).await;
        if !driven {
            // A driverless task that breaks the liveness invariant is liveness's own
            // recovery (a technical stop to the coordinator), never a second route.
            let t = task.to_owned();
            let violation = self
                .host
                .executor
                .read(move |db| liveness::verdict(db, &t))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if matches!(violation, liveness::Verdict::Violation(_)) {
                return Ok(None);
            }
        }
        // The same serial lane as every other background control.
        let Some(serial) = self.background_control().await else {
            return Ok(Some(watchdog::IDLE_SECS));
        };
        let (t, o, now) = (task.to_owned(), owner.clone(), unix_seconds());
        let attempt_due = self
            .host
            .executor
            .read(move |db| watchdog::check(db, &t, now))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let watchdog::Check::Due { attempt, .. } = attempt_due else {
            return Ok(None);
        };
        let action = match (driven, attempt) {
            (true, 1) => "wake",
            (true, _) => "restart_driver",
            (false, _) => "resume",
        };
        let t = task.to_owned();
        let fired = self
            .host
            .executor
            .write(move |db| {
                cortex_core::ownership::check_tx(db, &t, &o)?;
                watchdog::record_tx(db, &t, now, action, driven)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        drop(serial);
        let Some(fired) = fired else {
            return Ok(None);
        };
        eprintln!(
            "workspace-service: scheduling watchdog: a {} task recorded nothing for {} s with no turn, command or wait; action {action}, attempt {attempt}",
            fired["state"].as_str().unwrap_or("active"),
            fired["idle_seconds"]
        );
        match action {
            "wake" => {
                self.wake.notify_waiters();
                self.host.capacity_changed.notify_waiters();
                self.host.dependency_changed.notify_waiters();
            }
            "restart_driver" => {
                if self.release_driver(task).await {
                    self.resume_task(task.to_owned(), owner.clone()).await?;
                } else {
                    eprintln!(
                        "workspace-service: scheduling watchdog: the task's driver did not end within {} s of its cancel; it is left running",
                        DRIVER_RELEASE.as_secs()
                    );
                }
            }
            _ => self.resume_task(task.to_owned(), owner.clone()).await?,
        }
        Ok(Some(watchdog::gap_after(attempt)))
    }

    /// An interrupted turn (an engine exit, a service restart, a stalled driver or any
    /// other runtime-side interrupt) that left the task RECOVERING with nobody owed to
    /// act never waits for the owner: after a short grace the runtime continues it
    /// through the owner's Continue transition and the ordinary coordinator relaunch,
    /// and a repeated interruption takes the next rung of the strategy ladder. Each
    /// decision records `TASK_INTERRUPTION_CONTINUED`. Returns seconds until the next look
    /// is owed, if any.
    pub(super) async fn continue_interrupted(
        self: &Arc<Self>,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<Option<i64>> {
        if *self.stop.borrow() || self.pull_drivers.lock().await.contains(task) {
            return Ok(None);
        }
        let (t, now) = (task.to_owned(), unix_seconds());
        let check = self
            .host
            .executor
            .read(move |db| watchdog::interruption(db, &t, now))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        match check {
            watchdog::Interruption::None => return Ok(None),
            watchdog::Interruption::NotBefore(wait) => return Ok(Some(wait)),
            _ => {}
        }
        if self.driven(task).await || self.busy(task).await {
            return Ok(Some(watchdog::INTERRUPTION_GRACE_SECS));
        }
        if self.archive_fenced(task, true).await? {
            return Ok(None);
        }
        let Some(serial) = self.background_control().await else {
            return Ok(Some(watchdog::INTERRUPTION_GRACE_SECS));
        };
        let (t, o, now) = (task.to_owned(), owner.clone(), unix_seconds());
        let recorded = self
            .host
            .executor
            .publication(move |store| {
                store.write(|db| {
                    cortex_core::ownership::check_tx(db, &t, &o)?;
                    if !matches!(
                        watchdog::interruption(db, &t, now)?,
                        watchdog::Interruption::Escalate { .. }
                    ) {
                        // The same availability check as the owner's Continue.
                        cortex_core::deliverables::require_available(store, db, &t)?;
                    }
                    watchdog::continue_interruption_tx(db, &t, now)
                })
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?;
        drop(serial);
        let recorded = match recorded {
            Ok(Some(recorded)) => recorded,
            Ok(None) => return Ok(None),
            Err(error) => {
                eprintln!(
                    "workspace-service: an interrupted turn was not continued ({})",
                    error.code()
                );
                return Ok(Some(watchdog::IDLE_SECS));
            }
        };
        eprintln!(
            "workspace-service: an interrupted turn ({}) is continued by the runtime: {}, repeat {}",
            recorded["reason"].as_str().unwrap_or("turn_interrupted"),
            recorded["action"].as_str().unwrap_or("continue"),
            recorded["repeats"]
        );
        if recorded["action"] == "escalate" {
            self.follow_continuation(task.to_owned()).await;
            return Ok(None);
        }
        let route = self.coordinator_route(task, None).await?;
        let t = task.to_owned();
        let goal: String = self
            .host
            .executor
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT goal FROM runtime_tasks WHERE task_id=?",
                    [&t],
                    |r| r.get(0),
                )?)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let prompt = format!(
            "{goal}\n\nContinue from the retained task state. The previous turn was interrupted; the runtime continues it."
        );
        self.continue_task(task.to_owned(), owner.clone(), prompt, route)
            .await?;
        Ok(None)
    }

    /// Cancel the task's driver and wait, bounded, for it to end. A task never has two
    /// drivers: `false` leaves the driver installed.
    async fn release_driver(&self, task: &str) -> bool {
        let done = {
            let pumps = self.pumps.lock().await;
            pumps.get(task).map(|pump| {
                pump.cancel.send_replace(true);
                pump.done.clone()
            })
        };
        let Some(mut done) = done else {
            return true;
        };
        tokio::time::timeout(DRIVER_RELEASE, async {
            while !*done.borrow_and_update() {
                if done.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok()
    }
}

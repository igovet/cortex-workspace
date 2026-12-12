//! Bound, supervised verification and retry of environmental failures.
use super::*;
use crate::native_cargo::Mode as CargoMode;
use cortex_core::lifecycle::verification_repair;
use cortex_core::ports::CommandObservation;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

pub(crate) const SERVICE_STOPPED: &str = "native_service_stopped";

tokio::task_local! {
    static SHUTDOWN: watch::Receiver<bool>;
}

pub(crate) fn shutdown_fence() -> Option<watch::Receiver<bool>> {
    SHUTDOWN.try_with(Clone::clone).ok()
}

pub(crate) fn admit_launch(
    stop: Option<&watch::Receiver<bool>>,
) -> CoreResult<Option<watch::Ref<'_, bool>>> {
    let guard = stop.map(watch::Receiver::borrow);
    if guard.as_ref().is_some_and(|stopping| **stopping) {
        return Err(CoreError::Refused(SERVICE_STOPPED));
    }
    Ok(guard)
}

pub(crate) fn check_shutdown() -> CoreResult<()> {
    admit_launch(shutdown_fence().as_ref()).map(drop)
}

pub(crate) async fn with_shutdown<F: std::future::Future>(
    stop: Option<watch::Receiver<bool>>,
    future: F,
) -> F::Output {
    match stop {
        Some(stop) => SHUTDOWN.scope(stop, future).await,
        None => future.await,
    }
}

#[cfg(test)]
mod shutdown_admission_regressions {
    use super::*;

    #[test]
    fn shutdown_fence_rejects_launch_after_service_stop() {
        let (stop, _) = watch::channel(true);
        let receiver = stop.subscribe();
        let error = admit_launch(Some(&receiver)).expect_err("stopped service admitted launch");
        assert_eq!(error.code(), SERVICE_STOPPED);
    }

    #[test]
    fn shutdown_fence_allows_launch_before_service_stop() {
        let (stop, _) = watch::channel(false);
        let receiver = stop.subscribe();
        assert!(admit_launch(Some(&receiver)).is_ok());
    }
}

fn deterministic_write_denial(
    receipt: &Value,
    environment: Option<&str>,
    checkout_digest: Option<&str>,
) -> Option<String> {
    let digest = checkout_digest?;
    let observation = &receipt["observation"];
    if environment != Some("verification_output_write_denied")
        || observation["complete"] != true
        || observation["output_truncated"] != false
    {
        return None;
    }
    completion::verifier_output_write_diagnostic(observation)?;
    let mut diagnostics: Vec<_> = ["stdout", "stderr"]
        .into_iter()
        .filter_map(|field| observation[field].as_str())
        .flat_map(str::lines)
        .filter(|line| line.contains("error TS5033:"))
        .collect();
    diagnostics.sort_unstable();
    diagnostics.dedup();
    let evidence = json!([
        receipt["revision_digest"],
        receipt["checkout"],
        receipt["source_evidence"]["kind"],
        digest,
        diagnostics,
    ]);
    Some(format!(
        "{:x}",
        Sha256::digest(evidence.to_string().as_bytes())
    ))
}

/// Immutable authority for one driver-owned verification run. The scheduling
/// mutex is released, so every state-changing transaction must revalidate it.
pub(crate) struct VerificationIntent {
    pub(crate) run: String,
    pub(crate) checkout_digest: Option<String>,
    revision: i64,
    plan: String,
    authority: (Option<i64>, Option<i64>, String),
    checkout: cortex_core::workspace::worktrees::ExecutionCheckout,
}

impl VerificationIntent {
    pub(crate) fn check(
        &self,
        db: &rusqlite::Connection,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<()> {
        ownership::check_tx(db, task, owner)?;
        if domain::task_tx(db, task)? != (TaskState::Verifying, self.revision)
            || lifecycle::automatic::held(db, task)?
        {
            return Err(CoreError::Refused("verification_intent_missing"));
        }
        let plan: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        let active: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?1 AND actor='native-verifier'
                AND request_key=?2 AND operation='native_verification_intent'
                AND NOT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?1 AND actor='native-verifier-finish'
                    AND request_key=?2 AND operation='native_verification_finished'))",
            (task, &self.run), |r| r.get(0))?;
        if !active
            || plan != self.plan
            || completion::verification_authority(db, task)? != self.authority
        {
            return Err(CoreError::Refused("verification_intent_missing"));
        }
        if !cortex_core::workspace::worktrees::receipt_matches(
            db,
            task,
            &self.checkout.evidence(owner.epoch).unwrap_or(Value::Null),
            true,
        )? {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        if scheduler::policy::review_writer_tx(db, task)?.is_some() {
            return Err(CoreError::Refused("verification_checkout_busy"));
        }
        Ok(())
    }

    pub(crate) fn check_observation(
        &self,
        db: &rusqlite::Connection,
        task: &str,
        snapshot: &completion::EvidenceSnapshot,
    ) -> CoreResult<()> {
        if !completion::verification_observation_matches(db, task, snapshot, &self.authority.2)? {
            return Err(CoreError::Refused("verification_review_revision_changed"));
        }
        Ok(())
    }

    pub(crate) fn check_checkout(
        &self,
        checkout: &cortex_core::workspace::worktrees::ExecutionCheckout,
        epoch: i64,
    ) -> CoreResult<()> {
        if self.checkout.path() != checkout.path()
            || self.checkout.evidence(epoch) != checkout.evidence(epoch)
        {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        Ok(())
    }
}

impl NativeHost {
    /// Runs the plan's verification commands once on the reviewed binding and records
    /// the outcome. An environmental outcome (`completion::verifier_environment`) is
    /// rerun once by the runtime itself (`VERIFICATION_RERUN`, no model call); if it
    /// fails the same way again, the verification becomes the runtime's own wait
    /// (`VERIFICATION_ENVIRONMENT_WAIT`, no replan and no ladder rung) and is run again
    /// after bounded backoff, after which the runtime asks the owner one question.
    /// A repeated write-denied diagnostic on unchanged inputs stops automatic retries.
    /// A failure that may come from the host (`verification_repair::classify`: a
    /// `timeout`, `memory_pressure` or `test_failure`) of a run with no other failure is
    /// rerun once, only that command and alone on the host; a test that passes on the
    /// rerun is recorded as flaky (`VERIFICATION_FLAKY_TEST`) and only a repeat failure
    /// counts. The first product or test failure of a command in the task is also run
    /// once on the task's base revision (`verifier_base`): an identical failure there
    /// records a broken verifier (`VERIFIER_BROKEN`). After a targeted verification repair
    /// the previously failed commands run first and a repeated failure among them ends the
    /// run; the full set must still pass. A real failure stays a failure; nothing
    /// unverified is recorded as passed.
    pub(super) async fn verify_plan(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Verified> {
        let stop = self.shutdown.subscribe();
        admit_launch(Some(&stop)).map(drop)?;
        // A verification waiting for its environment is not run, nor the project
        // observed, before its recheck is due.
        let (t, o) = (task.to_owned(), owner.clone());
        let Some(wait) = recv(self.executor.read(move |db| {
            ownership::check_tx(db, &t, &o)?;
            if domain::task_tx(db, &t)? != (TaskState::Verifying, revision) {
                return Ok(None);
            }
            Ok(Some(completion::verification_wait_tx(db, &t)?))
        })?)
        .await?
        else {
            return Ok(Verified::Recorded);
        };
        let now = unix_now()?;
        let rechecking = match &wait {
            Some(w) => {
                let due = w["retry_not_before"].as_f64().unwrap_or(0.0);
                if due > now {
                    return Ok(Verified::Waiting(std::time::Duration::from_secs_f64(
                        due - now,
                    )));
                }
                true
            }
            None => false,
        };
        let started = std::time::Instant::now();
        let result = with_shutdown(
            Some(stop),
            self.run_verification(task, owner, revision, rechecking),
        )
        .await;
        let outcome = match &result {
            Ok(Verified::Waiting(_) | Verified::CheckoutBlocked | Verified::Replanned) => {
                cortex_core::observability::Outcome::Waiting
            }
            _ => crate::native_timing::outcome(&result),
        };
        crate::native_timing::record(
            &self.executor,
            task,
            cortex_core::observability::Scope::Task,
            cortex_core::observability::Category::VerificationRun,
            outcome,
            started.elapsed(),
        )
        .await;
        result
    }

    async fn run_verification(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
        rechecking: bool,
    ) -> CoreResult<Verified> {
        check_shutdown()?;
        let started = std::time::Instant::now();
        // One observation anchors preflight, the recorded intent, every post-command
        // drift check and the final record. The binding is either reviewed content or
        // the content observed when accepting an explicit owner finish choice.
        let checkout = self.execution_checkout(task, owner).await?;
        let root = checkout.path().to_owned();
        let mut e = native_effects::observe(root.clone()).await?;
        e.checkout_evidence = checkout.evidence(owner.epoch);
        crate::native_change_set::bind_task_files(&self.executor, &root, task, &mut e).await?;
        let e = std::sync::Arc::new(e);
        let digest = if e.incomplete || e.metadata_only || e.cap_reached {
            None
        } else {
            e.project_digest.clone()
        };
        let t = task.to_owned();
        let o = owner.clone();
        let intent_digest = digest.clone();
        let preflight = std::sync::Arc::clone(&e);
        let intent_checkout = checkout.clone();
        let run = format!("verify-{}", native_effects::identity()?);
        let shutdown = shutdown_fence();
        let intent = recv(self.executor.write(move |db| {
            let _admitted = admit_launch(shutdown.as_ref())?;
            ownership::check_tx(db, &t, &o)?;
            if domain::task_tx(db, &t)? != (TaskState::Verifying, revision)
                || lifecycle::automatic::held(db, &t)?
            {
                return Ok(None);
            }
            if scheduler::policy::review_writer_tx(db, &t)?.is_some() {
                return Err(CoreError::Refused("verification_checkout_busy"));
            }
            // A run of this revision that started and never finished (a restart or crash
            // mid-run) has an unknown outcome: it is settled as unknown and verification
            // runs again, instead of every later verification of the revision being refused.
            completion::settle_interrupted_verification_tx(db, &t)?;
            match completion::verification_preflight_tx(db, &t, &preflight) {
                Err(e) if e.code() == "verification_review_revision_changed" => {
                    completion::review_changed_checkout_tx(db, &t, &preflight)?;
                    return Ok(None);
                }
                result => result?,
            }
            // A sprint planning task without commands: the runtime verifies its reviewed plan.
            if lifecycle::sprint_planning::uses_runtime_verification(db, &t)? {
                lifecycle::sprint_planning::verify_tx(db, &t)?;
                return Ok(None);
            }
            let p: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [&t],
                |r| r.get(0),
            )?;
            let commands =
                completion::verification_commands(db, &t, &serde_json::from_str::<Value>(&p)?)?;
            let bound = completion::current_binding_digest(db, &t, &preflight)?;
            let authority = completion::verification_authority(db, &t)?;
            let retained = json!({"revision":revision,"digest":intent_digest,"binding_digest":bound,
                "review_event":authority.0,"owner_close_event":authority.1,"owner_epoch":o.epoch,
                "checkout":intent_checkout.evidence(o.epoch),"commands":commands});
            lifecycle::request_tx(
                db,
                &t,
                "native-verifier",
                &run,
                "native_verification_intent",
                &retained,
                || Ok(retained.clone()),
            )?;
            let intent = VerificationIntent {
                run,
                revision,
                checkout_digest: intent_digest,
                plan: p,
                authority,
                checkout: intent_checkout,
            };
            intent.check(db, &t, &o)?;
            // After a targeted verification repair the commands that failed run
            // first; the rest of the set still runs before anything passes.
            let first = cortex_core::lifecycle::verification_repair::rerun_first(db, &t)?;
            let mut order: Vec<usize> = (0..commands.len())
                .filter(|i| first.contains(&json!(commands[*i])))
                .collect();
            let prioritized = order.len();
            order.extend((0..commands.len()).filter(|i| !first.contains(&json!(commands[*i]))));
            Ok(Some((
                commands,
                bound,
                std::sync::Arc::new(intent),
                order,
                prioritized,
            )))
        })?)
        .await;
        let intent = match intent {
            Err(error) if error.code() == "verification_checkout_busy" => {
                return Ok(Verified::CheckoutBlocked);
            }
            result => result?,
        };
        let Some((commands, bound, intent, order, prioritized)) = intent else {
            return Ok(Verified::Recorded);
        };
        let run = intent.run.clone();
        let t = task.to_owned();
        let peer_candidate = recv(self.executor.read(move |db| {
            Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM tasks src JOIN tasks peer ON peer.project_root=src.project_root AND peer.id!=src.id JOIN runtime_tasks r ON r.task_id=peer.id LEFT JOIN task_workspaces sw ON sw.task_id=src.id LEFT JOIN task_workspaces pw ON pw.task_id=peer.id WHERE src.id=?1 AND coalesce(sw.workspace_root,src.project_root)=coalesce(pw.workspace_root,peer.project_root) AND r.state IN ('PLANNING','EXECUTING','REVIEWING','VERIFYING','RECONCILING')) OR EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_HANDOFF_RECEIVED')", [&t], |r| r.get::<_, bool>(0))?)
        })?).await?;
        let mut final_snapshot = e.clone();
        let mut keys = Vec::new();
        let mut observed_failure = false;
        let mut failures: Vec<(Vec<String>, Value)> = Vec::new();
        let mut all_exits_observed = true;
        for (position, index) in order.iter().copied().enumerate() {
            let argv = commands[index].clone();
            let before = final_snapshot.clone();
            // A separate, complete whole-checkout observation is needed for any
            // cross-task inference; the review binding may cover only task files.
            let before_peer = if peer_candidate {
                peer_witness(&root).await
            } else {
                None
            };
            let mode = if crate::native_cargo::selection(&argv).is_some()
                && !e.incomplete
                && !e.metadata_only
                && !e.cap_reached
            {
                CargoMode::Observe
            } else {
                CargoMode::Ordinary
            };
            let key = format!("{run}:{index}");
            let (mut receipt, mut environment, mut stale) = self
                .verification_run(
                    task, owner, &intent, index, &key, &argv, &bound, &digest, mode, false,
                )
                .await?;
            let mut key = key;
            let mut receipts = vec![receipt["tool_call_ref"].clone()];
            let first_environment =
                deterministic_write_denial(&receipt, environment, digest.as_deref());
            // The first environmental outcome of a fresh verification is rerun once,
            // exactly, by the runtime; a due recheck of a waiting verification is
            // itself that rerun.
            if let (Some(reason), false) = (
                environment.filter(|reason| *reason != "verification_snapshot_unavailable"),
                rechecking || stale.is_some() || observed_failure,
            ) {
                let (t, o, a, first) = (
                    task.to_owned(),
                    owner.clone(),
                    json!(argv),
                    receipt["tool_call_ref"].clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    completion::record_verification_rerun_tx(db, &t, &a, reason, &first)
                })?)
                .await?;
                key = format!("{run}:{index}:rerun");
                (receipt, environment, stale) = self
                    .verification_run(
                        task, owner, &intent, index, &key, &argv, &bound, &digest, mode, false,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
            }
            // A failure that may come from the host rather than the work (a timeout, a
            // memory kill or out-of-memory, a failing test) of a run with no other
            // failure yet is rerun once, only this command, alone on the host: it
            // starts only when no other heavy command holds a heavy slot and the host
            // is not under memory pressure. A failing test that passes on the rerun is
            // recorded as flaky and opens no repair cycle; only a repeat failure counts.
            if let (Some(class), None, None, false, 1) = (
                verification_repair::rerun_class(&receipt["observation"]),
                environment,
                stale.as_ref(),
                observed_failure,
                receipts.len(),
            ) {
                let reason = verification_repair::infrastructure_failure(&receipt["observation"])
                    .unwrap_or(class);
                let first_observation = receipt["observation"].clone();
                let (t, o, a, first) = (
                    task.to_owned(),
                    owner.clone(),
                    json!(argv),
                    receipt["tool_call_ref"].clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    verification_repair::record_rerun_tx(db, &t, &a, class, reason, &first)
                })?)
                .await?;
                key = format!("{run}:{index}:rerun");
                (receipt, environment, stale) = self
                    .verification_run(
                        task, owner, &intent, index, &key, &argv, &bound, &digest, mode, true,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
                if class == "test_failure"
                    && environment.is_none()
                    && receipt["observation"]["complete"] == true
                    && receipt["observation"]["exit_code"] == 0
                {
                    let (t, o, a) = (task.to_owned(), owner.clone(), json!(argv));
                    let (first, second) = (receipts[0].clone(), receipts[1].clone());
                    let scenarios = verification_repair::failure_signature(&first_observation, &[]);
                    let checking = intent.clone();
                    recv(self.executor.write(move |db| {
                        checking.check(db, &t, &o)?;
                        verification_repair::record_flaky_tx(db, &t, &a, &first, &second, &scenarios)
                    })?)
                    .await?;
                }
            }
            if let Some(first_build) = stale {
                let current = self.execution_checkout(task, owner).await?;
                intent.check_checkout(&current, owner.epoch)?;
                if native_effects::observe_digest(root.clone())
                    .await
                    .ok()
                    .as_ref()
                    != digest.as_ref()
                {
                    let (t, o, r, last) = (task.to_owned(), owner.clone(), run.clone(), key);
                    let checking = intent.clone();
                    recv(self.executor.write(move |db| {
                        checking.check(db, &t, &o)?;
                        lifecycle::request_tx(db, &t, "native-verifier-finish", &r, "native_verification_finished",
                            &json!({"last_output":last}), || Ok(json!({
                                "settled":true,"last_output":last,"reason":"source_changed_before_cargo_rebuild"
                            })))?;
                        Ok(())
                    })?).await?;
                    // Let the next normal preflight read the active review binding.
                    return Ok(Verified::Waiting(std::time::Duration::from_millis(200)));
                }
                let (t, o, first, r) = (
                    task.to_owned(),
                    owner.clone(),
                    receipt["tool_call_ref"].clone(),
                    run.clone(),
                );
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    let active = checking.revision;
                    lifecycle::event_tx(db, &t, "NATIVE_CARGO_ARTIFACT_REBUILD",
                        json!({"stale_ref":first,"built_ref":first_build,"run":r,"revision":active}))?;
                    Ok(())
                })?).await?;
                key = format!("{run}:{index}:cargo-rebuild");
                (receipt, environment, _) = self
                    .verification_run(
                        task,
                        owner,
                        &intent,
                        index,
                        &key,
                        &argv,
                        &bound,
                        &digest,
                        CargoMode::Rebuild,
                        false,
                    )
                    .await?;
                receipts.push(receipt["tool_call_ref"].clone());
            }
            // Drift is a change of what the review bound: with a task-file binding,
            // another actor's edit elsewhere in the checkout is not drift.
            let current = self.execution_checkout(task, owner).await?;
            intent.check_checkout(&current, owner.epoch)?;
            let mut fresh = native_effects::observe(root.clone()).await?;
            fresh.checkout_evidence = current.evidence(owner.epoch);
            crate::native_change_set::bind_task_files(&self.executor, &root, task, &mut fresh)
                .await?;
            let after_peer = if before_peer.is_some() {
                peer_witness(&root).await
            } else {
                None
            };
            let t = task.to_owned();
            let o = owner.clone();
            let checking = intent.clone();
            let expected = bound.clone();
            let (fresh, matches_binding) = recv(self.executor.read(move |db| {
                checking.check(db, &t, &o)?;
                let matches =
                    completion::verification_observation_matches(db, &t, &fresh, &expected)?;
                Ok((std::sync::Arc::new(fresh), matches))
            })?)
            .await?;
            final_snapshot = fresh.clone();
            all_exits_observed &= receipt["observation"]["complete"] == true
                && receipt["observation"]["exit_code"].is_i64();
            if !matches_binding {
                // The bound bytes changed while the command ran. Its result does not
                // verify the new bytes (an unobserved exit is never a pass). Settle the
                // run before invalidating its binding.
                let outcome = if all_exits_observed {
                    "observed"
                } else {
                    "unknown"
                };
                let (t, o) = (task.to_owned(), owner.clone());
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":key}),||Ok(json!({"settled":true,"reason":"verification_review_revision_changed","last_output":key,
                            "outcome":outcome,"settled_by":"runtime_reverify"})))?;
                    completion::review_changed_checkout_tx(db,&t,&fresh)
                })?).await?;
                return Ok(Verified::Recorded);
            }
            if receipt["observation"]["failure"] == "verification_review_revision_changed" {
                // Admission already refused an exact mismatching observation.
                // If the bytes were restored meanwhile, reobserve under a fresh
                // intent instead of recording a check for an unstarted process.
                let (t, o, run, output) = (task.to_owned(), owner.clone(), run.clone(), key);
                let checking = intent.clone();
                recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":output}),||Ok(json!({
                            "settled":true,"reason":"verification_input_restored","last_output":output
                        })))?;
                    Ok(())
                })?).await?;
                return Ok(Verified::Replanned);
            }
            let checkout_unchanged = !fresh.incomplete
                && !fresh.metadata_only
                && !fresh.cap_reached
                && fresh.project_digest.as_ref() == digest.as_ref();
            let stable_identity = checkout_unchanged
                .then(|| deterministic_write_denial(&receipt, environment, digest.as_deref()))
                .flatten();
            let repeated_in_run = stable_identity.is_some()
                && stable_identity == first_environment
                && receipts.len() == 2
                && receipts[0].is_string()
                && receipts[1].is_string()
                && receipts[0] != receipts[1];
            if let Some(reason) = environment {
                if observed_failure {
                    let (t, o) = (task.to_owned(), owner.clone());
                    let checking = intent.clone();
                    let blocker = json!({"argv":argv,"reason":reason,"receipts":receipts});
                    let keys = canonical_keys(&keys);
                    recv(self.executor.write(move |db| {
                        checking.check(db, &t, &o)?;
                        completion::record_verification_failure_before_environment_tx(
                            db, &t, &keys, &fresh, &blocker,
                        )?;
                        let finish = json!({"settled":true,"reason":"verification_failed",
                            "environment_blocker":blocker,"last_output":key});
                        lifecycle::request_tx(
                            db,
                            &t,
                            "native-verifier-finish",
                            &run,
                            "native_verification_finished",
                            &finish,
                            || Ok(finish.clone()),
                        )?;
                        Ok(())
                    })?)
                    .await?;
                    return Ok(Verified::Recorded);
                }
                let (t, o, a) = (task.to_owned(), owner.clone(), json!(argv));
                let remaining_commands: Vec<Vec<String>> = order[position + 1..]
                    .iter()
                    .map(|i| commands[*i].clone())
                    .collect();
                let checking = intent.clone();
                let wait = recv(self.executor.write(move |db| {
                    checking.check(db, &t, &o)?;
                    lifecycle::request_tx(db,&t,"native-verifier-finish",&run,"native_verification_finished",
                        &json!({"last_output":key}),||Ok(json!({"settled":true,"reason":"verifier_environment","environment":reason,"last_output":key})))?;
                    let evidence = completion::VerificationRetryEvidence {
                        deterministic: stable_identity.as_deref().map(|identity| completion::DeterministicVerificationFailure {
                            identity, repeated_in_run,
                        }),
                        remaining_commands: &remaining_commands,
                    };
                    completion::record_verification_wait_tx(db, &t, &a, reason, &json!(receipts), unix_now()?, evidence)
                })?)
                .await?;
                // A completed technical retry budget hands the exact check to
                // the task's coordinator before a decision can reach the owner.
                if wait["technical_consultation"] == true {
                    return Ok(Verified::Recorded);
                }
                let left = wait["retry_after_s"].as_u64().unwrap_or(60);
                return Ok(Verified::Waiting(std::time::Duration::from_secs(left)));
            }
            let t = task.to_owned();
            let o = owner.clone();
            let observation = &receipt["observation"];
            let failed_here = observation["complete"] == true
                && observation["output_truncated"] == false
                && observation["failure"].is_null()
                && observation["signal"].is_null()
                && observation["exit_code"]
                    .as_i64()
                    .is_some_and(|code| (1..126).contains(&code));
            observed_failure |= failed_here;
            if failed_here {
                failures.push((argv.clone(), observation.clone()));
            }
            keys.push((index, key.clone()));
            let witness = matching_peer_witness(before_peer, after_peer, &receipt);
            let checking = intent.clone();
            recv(self.executor.write(move |db| {
                checking.check(db, &t, &o)?;
                if let Some(witness) = witness {
                    lifecycle::request_tx(
                        db,
                        &t,
                        "native-verifier-witness",
                        &key,
                        "verification_witness",
                        &witness,
                        || Ok(witness.clone()),
                    )?;
                }
                let observed = CommandObservation {
                    complete: receipt["observation"]["complete"] == true,
                    exit_code: receipt["observation"]["exit_code"]
                        .as_i64()
                        .map(|v| v as i32),
                    receipt_ref: receipt["tool_call_ref"].as_str().unwrap().into(),
                };
                completion::retain_check_with_inputs_tx(
                    db,
                    &t,
                    &o,
                    &key,
                    &argv,
                    &observed,
                    &fresh,
                    Some(&before),
                )?;
                Ok(())
            })?)
            .await?;
            // A previously failed command that fails again after its repair ends the run:
            // the rest stays owed and the failure routes again with exact evidence.
            if failed_here && position < prioritized {
                break;
            }
        }
        // The first product or test failure of a plan-supplied command in the task is run
        // once against the task's base revision before the failure is recorded.
        for (argv, observation) in &failures {
            self.check_verifier_base(task, owner, &intent, &checkout, revision, argv, observation)
                .await?;
        }
        let keys = canonical_keys(&keys);
        let t = task.to_owned();
        let o = owner.clone();
        let checkout_id = checkout.worktree.as_ref().map(|w| w.id.clone());
        let verified = recv(self.executor.publication(move |store| {
            store.write(|db| {
                intent.check(db, &t, &o)?;
                let ready = require_producer_outputs_tx(store, db, &t, false)?;
                if ready {
                    let passed =
                        completion::record_verification_tx(db, &t, &keys, &final_snapshot)?;
                    if passed && !keys.is_empty() {
                        let checkouts = match &checkout_id {
                            Some(id) => vec![id.clone()],
                            None => cortex_core::workspace::worktrees::assignments::integrated_checkout_ids(db, &t)?,
                        };
                        let elapsed_ms = u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX)
                            .max(1);
                        for id in checkouts {
                            lifecycle::event_tx(
                                db,
                                &t,
                                "NATIVE_WORKTREE_VERIFICATION_TIME",
                                json!({"checkout_id":id, "run":run, "elapsed_ms":elapsed_ms,
                                    "canonical_checkout":checkout_id.is_none()}),
                            )?;
                        }
                    }
                }
                lifecycle::request_tx(
                    db,
                    &t,
                    "native-verifier-finish",
                    &run,
                    "native_verification_finished",
                    &json!({"keys":keys}),
                    || Ok(json!({"settled":true})),
                )?;
                Ok(ready)
            })
        })?)
        .await?;
        Ok(if verified {
            Verified::Recorded
        } else {
            Verified::Replanned
        })
    }

    async fn record_verification_interruption(
        &self,
        task: &str,
        run: &str,
        index: usize,
    ) -> CoreResult<()> {
        let (task, run) = (task.to_owned(), run.to_owned());
        recv(self.executor.write(move |db| {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_VERIFICATION_INTERRUPTED",
                json!({"run":run,"index":index,"reason":SERVICE_STOPPED}),
            )?;
            Ok(())
        })?)
        .await
    }

    /// One run of one verification command under the run's intent: the receipt (its
    /// output retained under `key` as the runtime's own diagnostic) and whether its
    /// outcome was environmental (`completion::verifier_environment`), judged against
    /// the task's own worker runs of the same command on the same checkout.
    #[allow(clippy::too_many_arguments)]
    async fn verification_run(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        intent: &std::sync::Arc<VerificationIntent>,
        index: usize,
        key: &str,
        argv: &[String],
        bound: &str,
        digest: &Option<String>,
        mode: CargoMode,
        exclusive: bool,
    ) -> CoreResult<(Value, Option<&'static str>, Option<String>)> {
        let run = &intent.run;
        if let Err(stopped) = check_shutdown() {
            self.record_verification_interruption(task, run, index).await?;
            return Err(stopped);
        }
        let mut receipt = match self
            .owner_verify_mode(
                task,
                owner,
                argv,
                mode,
                Some((intent.clone(), index)),
                None,
                exclusive,
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                json!({"tool_call_ref":key,"argv":argv,"profile":"native-readonly-landlock-seccomp",
                "observation":{"complete":false,"failure":err.code(),"exit_code":null}})
            }
        };
        if receipt["observation"]["failure"] == SERVICE_STOPPED {
            self.record_verification_interruption(task, run, index).await?;
            return Err(CoreError::Refused(SERVICE_STOPPED));
        }
        // An immutable snapshot must match the complete preflight checkout
        // witness. The review may bind a narrower set of files.
        let container = argv.first().map(String::as_str) == Some("cortex-verify-container");
        if container
            && receipt["observation"]["complete"] == true
            && (digest
                .as_ref()
                .is_none_or(|d| receipt["source_evidence"]["source_digest"] != *d)
                || receipt["source_evidence"]["kind"] != "immutable_snapshot"
                || receipt["rerun_checkout_digest"] != json!(digest)
                || receipt["shared_verification"]["cleanup_confirmed"] != true
                || receipt["observation"]["output_truncated"] != false)
        {
            receipt["observation"]["complete"] = json!(false);
            receipt["observation"]["failure"] = json!("shared_verification_snapshot_mismatch");
        }
        // The owner verifier observes the bytes again immediately after the
        // selected command. An absent or changed source witness cannot bind Cargo.
        if digest
            .as_ref()
            .is_none_or(|d| receipt["cargo_artifact"]["observed_checkout_digest"] != *d)
            || receipt["observation"]["complete"] != true
        {
            receipt.as_object_mut().unwrap().remove("cargo_artifact");
        }
        if mode == CargoMode::Rebuild
            && receipt["observation"]["exit_code"] == 0
            && !receipt["cargo_artifact"].is_object()
        {
            receipt["observation"]["complete"] = json!(false);
            receipt["observation"]["failure"] = json!("cargo_artifact_unobservable");
        }
        if mode != CargoMode::Ordinary {
            receipt["cargo_artifact_status"] = json!(if !receipt["cargo_artifact"].is_object() {
                "unknown"
            } else if receipt["cargo_artifact"]["fresh"] == false {
                "built"
            } else {
                "reused"
            });
        }
        // The review binding identifies the work being checked. For live commands,
        // checkout digests are observations and do not identify runtime inputs.
        receipt["revision_digest"] = json!(bound);
        receipt["observed_checkout_digest"] = json!(digest);
        if !container {
            if !receipt["initial_live_verification"].is_object() {
                receipt["source_evidence"]["kind"] = json!("live_checkout");
            }
            receipt["source_evidence"]["preflight_checkout_digest"] = json!(digest);
        }
        receipt["owner_epoch"] = json!(owner.epoch);
        receipt["run"] = json!(run);
        let t = task.to_owned();
        let mut raw = receipt.clone();
        let run_key = run.to_owned();
        let output_key = key.to_owned();
        let digests = [bound.to_owned(), digest.clone().unwrap_or_default()];
        let argv = argv.to_vec();
        let (environment, stale, raw) = recv(self.executor.write(move|db|{
            // A command already dispatched under this intent is an observed
            // effect even if later state/epoch/project changes disqualify it.
            let revision: Option<i64>=db.query_row("SELECT json_extract(result_json,'$.revision') FROM runtime_requests WHERE task_id=? AND actor='native-verifier' AND request_key=? AND operation='native_verification_intent'",(&t,&run_key),|r|r.get(0)).optional()?;
            if revision.is_none() {return Err(CoreError::Refused("verification_intent_missing"));}
            if raw["revision"].as_i64() != revision && mode != CargoMode::Ordinary {
                raw.as_object_mut().unwrap().remove("cargo_artifact");
                raw["cargo_artifact_status"] = json!("unknown");
                raw["observation"]["complete"] = json!(false);
                raw["observation"]["failure"] = json!("verification_intent_missing");
            }
            let mut stale = None;
            if mode == CargoMode::Observe && raw["cargo_artifact"]["fresh"] == true {
                let prior = prior_cargo_build(db, &t, &raw)?;
                if let Some((reference, build)) = prior {
                    if crate::native_cargo::stale(&raw["cargo_artifact"], &build) {
                        stale = Some(reference.clone());
                    }
                    raw["cargo_artifact_prior_ref"] = json!(reference);
                    raw["cargo_artifact"]["build_observed_checkout_digest"] = build["observed_checkout_digest"].clone();
                } else {
                    raw["cargo_artifact_status"] = json!("unknown");
                }
                // The current source is observed at reuse; only the older
                // compiler receipt can identify what the artifact was built from.
                raw["cargo_artifact"].as_object_mut().unwrap().remove("observed_checkout_digest");
            }
            if let Some(first_build) = &stale {
                raw["cargo_artifact_status"] = json!("stale");
                raw["cargo_artifact_prior_ref"] = json!(first_build);
                raw["cargo_artifact_observed_exit"] = raw["observation"]["exit_code"].clone();
                raw["observation"]["complete"] = json!(false);
                raw["observation"]["failure"] = json!("cargo_artifact_stale");
            }
            let observation=&raw["observation"];
            let failed=observation["complete"]==true && observation["exit_code"].as_i64().is_some_and(|c|c!=0);
            let worker_passed=mode != CargoMode::Rebuild && failed && completion::worker_passed_tx(db,&t,&argv,&[digests[0].as_str(),digests[1].as_str()],&raw)?;
            let environment = if observation["failure"] == "verification_review_revision_changed" {
                None
            } else {
                completion::verifier_environment(observation, worker_passed)
            };
            if matches!(
                environment,
                Some("verification_output_write_denied" | "verification_setup_permission_denied")
            ) {
                let diagnostic = match environment {
                    Some("verification_output_write_denied") => {
                        completion::verifier_output_write_diagnostic(observation)
                    }
                    Some("verification_setup_permission_denied") => {
                        completion::verifier_setup_permission_diagnostic(observation)
                    }
                    _ => None,
                }
                .map(|line| {
                    crate::machine::redact_display_text(&line.chars().take(1000).collect::<String>())
                });
                raw["verifier_environment"] = json!({"reason":environment,"diagnostic":diagnostic});
            }
            lifecycle::request_tx(db,&t,"native-verifier-output",&output_key,"native_command_output",&raw,||Ok(raw.clone()))?;
            Ok((environment, stale, raw))
        })?).await?;
        Ok((raw, environment, stale))
    }
}

/// The retained check keys of a run in plan order, whatever order the commands ran in.
fn canonical_keys(keys: &[(usize, String)]) -> Vec<String> {
    let mut keys = keys.to_vec();
    keys.sort_by_key(|(index, _)| *index);
    keys.into_iter().map(|(_, key)| key).collect()
}

/// A witness is deliberately optional: detached HEAD, inaccessible Git, incomplete
/// observations and oversized manifests cannot support cross-task attribution.
type PeerWitness = (
    String,
    String,
    String,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    crate::native_change_set::Snapshot,
);
async fn peer_witness(root: &std::path::Path) -> Option<PeerWitness> {
    let branch = native_effects::git_with_limit(root, &["symbolic-ref", "--quiet", "HEAD"], 4096)
        .await
        .ok()?;
    let branch = std::str::from_utf8(&branch).ok()?.trim_end_matches('\n');
    if !branch.starts_with("refs/heads/") || branch.contains('\n') {
        return None;
    }
    let cwd = std::fs::canonicalize(root).ok()?.to_str()?.to_owned();
    let (snapshot, manifest, raw) = native_effects::observe_review_manifest(root.to_owned())
        .await
        .ok()?;
    let manifest = manifest?;
    if manifest.len() > 5_000
        || manifest
            .iter()
            .chain(raw.iter())
            .map(|(p, h)| p.len() + h.len())
            .sum::<usize>()
            > 1_000_000
    {
        return None;
    }
    let dirty = crate::native_change_set::snapshot(root.to_owned()).await;
    if dirty.as_ref().ok()?.len() > 5_000 {
        return None;
    }
    Some((
        branch.to_owned(),
        cwd,
        snapshot.project_digest?,
        manifest,
        raw,
        dirty,
    ))
}

fn matching_peer_witness(
    before: Option<PeerWitness>,
    after: Option<PeerWitness>,
    receipt: &Value,
) -> Option<Value> {
    let (branch, cwd, digest, manifest, files, dirty) = before?;
    let (end_branch, end_cwd, end_digest, end_manifest, end_files, end_dirty) = after?;
    if branch != end_branch
        || cwd != end_cwd
        || digest != end_digest
        || manifest != end_manifest
        || files != end_files
        || dirty != end_dirty
        || receipt["source_evidence"]["kind"] == "npm_source_snapshot"
        || receipt["observed_checkout_digest"] != digest
        || receipt["observation"]["complete"] != true
        || receipt["observation"]["output_truncated"] != false
    {
        return None;
    }
    Some(
        json!({"receipt_ref":receipt["tool_call_ref"],"branch":branch,"cwd":cwd,
        "checkout_digest":digest,"manifest":manifest,"files":files,"dirty_paths":dirty.ok()?.keys().collect::<Vec<_>>()}),
    )
}

fn prior_cargo_build(
    db: &rusqlite::Connection,
    task: &str,
    current: &Value,
) -> CoreResult<Option<(String, Value)>> {
    let mut query = db.prepare(
        "SELECT output.result_json FROM (
           SELECT rowid AS receipt_order,result_json FROM runtime_requests WHERE task_id=? AND actor='native-verifier-output'
           AND operation='native_command_output' ORDER BY rowid DESC LIMIT 64
         ) output JOIN runtime_requests intent
           ON intent.task_id=?1 AND intent.actor='native-verifier'
           AND intent.operation='native_verification_intent'
           AND intent.request_key=json_extract(output.result_json,'$.run')
           AND json_extract(intent.result_json,'$.revision')=json_extract(output.result_json,'$.revision')
           AND json_extract(intent.result_json,'$.digest')=json_extract(output.result_json,'$.cargo_artifact.observed_checkout_digest')
         WHERE json_extract(output.result_json,'$.cargo_artifact.fresh')=0
           AND json_extract(output.result_json,'$.cargo_artifact.private_target')=0
           AND json_extract(output.result_json,'$.cargo_artifact.binary_sha256')=?2
           AND json_extract(output.result_json,'$.owner_epoch')=?3 ORDER BY output.receipt_order DESC",
    )?;
    let mut found: Option<(String, Value)> = None;
    for raw in query.query_map(
        (
            task,
            current["cargo_artifact"]["binary_sha256"].as_str(),
            current["owner_epoch"].as_i64(),
        ),
        |row| row.get::<_, String>(0),
    )? {
        let earlier: Value = serde_json::from_str(&raw?)?;
        if earlier["argv"] == current["argv"]
            && earlier["cwd"] == current["cwd"]
            && earlier["checkout"] == current["checkout"]
            && earlier["tool_call_ref"].is_string()
            && crate::native_cargo::same_artifact(
                &current["cargo_artifact"],
                &earlier["cargo_artifact"],
            )
        {
            let artifact = &earlier["cargo_artifact"];
            if let Some((_, selected)) = &found {
                if selected["observed_checkout_digest"] != artifact["observed_checkout_digest"] {
                    return Ok(None);
                }
            } else {
                found = Some((
                    earlier["tool_call_ref"].as_str().unwrap().to_owned(),
                    artifact.clone(),
                ));
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod cargo_provenance_tests {
    use super::*;

    #[test]
    fn deterministic_write_denial_binds_complete_output_and_exact_inputs() {
        let reason = Some("verification_output_write_denied");
        let diagnostic = "error TS5033: Could not write file '/src/dist/index.js': EACCES.";
        let mut receipt = json!({
            "revision_digest":"reviewed-files",
            "observation":{"complete":true,"output_truncated":false,"stderr":diagnostic},
        });
        let key = deterministic_write_denial(&receipt, reason, Some("source")).unwrap();
        assert_eq!(
            deterministic_write_denial(&receipt, reason, Some("source")),
            Some(key.clone())
        );
        assert_ne!(
            deterministic_write_denial(&receipt, reason, Some("edited")),
            Some(key.clone())
        );
        assert!(deterministic_write_denial(&receipt, reason, None).is_none());
        receipt["observation"]["stderr"] =
            json!("error TS5033: Could not write file '/src/dist/other.js': EACCES.");
        assert_ne!(
            deterministic_write_denial(&receipt, reason, Some("source")),
            Some(key)
        );
        receipt["observation"]["output_truncated"] = json!(true);
        assert!(deterministic_write_denial(&receipt, reason, Some("source")).is_none());
    }

    #[tokio::test]
    async fn a_later_verifier_environment_block_keeps_the_observed_check_failure() {
        let project = std::env::temp_dir().join(format!(
            "cortex-verification-mixed-{}",
            native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&project).unwrap();
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _scratch = Scratch(project.clone());
        std::fs::write(project.join("input"), "original\n").unwrap();
        let key = cortex_core::ProjectKey::new(&project, cortex_core::StoreChannel::Dev).unwrap();
        let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap();
        let owner = host
            .create(
                "mixed".into(),
                "Verify combined outcomes".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let digest = native_effects::observe(project.clone())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let failed = json!(["/bin/sh", "-c", "echo 'failing fixture assertion'; exit 1"]);
        let blocked = json!(["/bin/sh", "-c",
            "if echo unsafe >input; then exit 99; fi; printf '%s\\n' \"error TS5033: Could not write file 'input': EACCES: permission denied\"; exit 2"]);
        let suffix = json!(["/bin/sh", "-c", "exit 0"]);
        let commands = json!([failed, blocked, suffix]);
        let revision = recv(host.executor.write(move |db| {
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id='mixed'",
                [json!({"tasks":[],"verification":commands}).to_string()])?;
            let revision = domain::task_tx(db, "mixed")?.1;
            lifecycle::event_tx(db, "mixed", "REVIEW_NOT_REQUIRED",
                json!({"revision":revision,"revision_digest":digest}))?;
            Ok(revision)
        }).unwrap()).await.unwrap();
        assert!(matches!(
            host.verify_plan("mixed", &owner, revision).await.unwrap(),
            Verified::Recorded
        ));
        assert_eq!(
            std::fs::read_to_string(project.join("input")).unwrap(),
            "original\n"
        );
        recv(host.executor.read(move |db| {
            assert_eq!(domain::task_tx(db, "mixed")?.0, TaskState::Planning);
            let raw: String = db.query_row("SELECT payload_json FROM runtime_events
                WHERE task_id='mixed' AND type='VERIFICATION_FAILED'", [], |row| row.get(0))?;
            let event: Value = serde_json::from_str(&raw)?;
            assert_eq!(event["checks"].as_array().unwrap().len(), 1);
            assert_eq!(event["checks"][0]["argv"], failed);
            assert_eq!(event["checks"][0]["exit_code"], 1);
            assert_eq!(event["unresolved_commands"], json!([failed, blocked, suffix]));
            assert_eq!(event["environment_blocker"]["argv"], blocked);
            assert_eq!(event["environment_blocker"]["reason"], "verification_output_write_denied");
            assert_eq!(event["environment_blocker"]["receipts"].as_array().unwrap().len(), 1);
            let context = cortex_core::recovery_context::snapshot(db, "mixed")?;
            let recovery = &context["verification_failure"];
            assert_eq!(recovery["failed_commands"][0]["argv"], failed);
            assert_eq!(recovery["environment_blocker"]["reason"], "verification_output_write_denied");
            let records: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='mixed'
                AND type IN ('VERIFICATION_PASSED','VERIFICATION_ENVIRONMENT_WAIT','VERIFICATION_RERUN')", [], |row| row.get(0))?;
            assert_eq!(records, 0);
            Ok(())
        }).unwrap()).await.unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn host_verification_does_not_block_an_independent_assignment_or_start_twice() {
        use std::{os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};

        struct Scratch {
            root: PathBuf,
            checkout: Option<PathBuf>,
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                if let Some(checkout) = &self.checkout {
                    let _ = Command::new("/usr/bin/git")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .current_dir(self.root.join("project"))
                        .args(["worktree", "remove", "--force"])
                        .arg(checkout)
                        .output();
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let mut scratch = Scratch {
            root: std::env::temp_dir().join(format!(
                "cortex-verification-concurrency-{}",
                native_effects::identity().unwrap()
            )),
            checkout: None,
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&scratch.root)
            .unwrap();
        let project = scratch.root.join("project");
        let worktrees = scratch.root.join("worktrees");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&worktrees).unwrap();
        std::fs::write(project.join(".gitignore"), "/verification-release\n").unwrap();
        std::fs::write(project.join("verify-fixture"),
            "i=0; while [ ! -f verification-release ]; do i=$((i + 1)); [ \"$i\" -lt 240 ] || exit 7; /bin/sleep 0.05; done\n",
        ).unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", ".gitignore", "verify-fixture"][..],
            &["commit", "-qm", "Fixture"][..],
        ] {
            assert!(Command::new("/usr/bin/git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&project)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Cortex Test")
                .env("GIT_AUTHOR_EMAIL", "cortex@example.test")
                .env("GIT_COMMITTER_NAME", "Cortex Test")
                .env("GIT_COMMITTER_EMAIL", "cortex@example.test")
                .status()
                .unwrap()
                .success());
        }
        let key = cortex_core::ProjectKey::new(&project, cortex_core::StoreChannel::Dev).unwrap();
        let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap();
        let started = host.executor.publication(move |store| {
            store.write(|db| {
                db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                    [store.key().checkout_root().to_str().unwrap()])?;
                Ok(())
            })?;
            let protocol = json!({"major":1,"minor":8});
            let draft = cortex_core::workspace::create_draft(store, "p", "owner", &json!({
                "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.create",
                "requestId":"create-a","target":"p","expectedVersion":"0","ownerEpoch":null,
                "payload":{"description":"Shared host verification A","checkout":{"kind":"worktree"}}
            }))?.receipt;
            cortex_core::workspace::start_native_worktree(store, "p", "owner", &json!({
                "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.start",
                "requestId":"start-a","target":draft["target"],"expectedVersion":"1",
                "ownerEpoch":null,"payload":{}
            }), &worktrees)
        }).unwrap().await.unwrap().unwrap();
        let task = started["task"].as_str().unwrap().to_owned();
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: started["owner"]["epoch"].as_i64().unwrap(),
        };
        let other_owner = host
            .create(
                "independent-b".into(),
                "Run independent worker".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let checkout = host.execution_checkout(&task, &owner).await.unwrap();
        assert_ne!(checkout.path(), project);
        scratch.checkout = Some(checkout.path().to_owned());
        let release = checkout.path().join("verification-release");
        let digest = native_effects::observe(checkout.path().to_owned())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let task_id = task.clone();
        let evidence = checkout.evidence(owner.epoch).unwrap();
        let command = json!(["/bin/sh", "verify-fixture"]);
        host.executor.write(move |db| {
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id=?",
                (json!({"tasks":[],"verification":[command]}).to_string(), &task_id))?;
            let revision = domain::task_tx(db, &task_id)?.1;
            lifecycle::event_tx(db, &task_id, "REVIEW_NOT_REQUIRED",
                json!({"revision":revision,"revision_digest":digest,"checkout":evidence["checkout"],"cwd":evidence["cwd"]}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',plan_json='{}' WHERE task_id='independent-b'", [])?;
            let revision = domain::task_tx(db, "independent-b")?.1;
            db.execute("INSERT INTO runtime_nodes VALUES ('independent-b',?,'independent','worker-backend-dev',
                'Make independent change','[]','[\"fixture.txt\"]','execution','pending',NULL,NULL)", [revision])?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        let spawned = std::sync::Arc::new(tokio::sync::Notify::new());
        let observer = spawned.clone();
        let checking = native_effects::PROCESS_SPAWN_OBSERVER.scope(
            Box::new(move |command| {
                if command.get_args().any(|arg| arg == "verify-fixture") {
                    observer.notify_one();
                }
            }),
            host.advance_step(task.clone(), owner.clone(), true),
        );
        let concurrent = async {
            // A hang guard, not a deadline under test: the verifier waits for the release
            // file, written only after this block, so a claim it blocked would wait forever.
            // It also covers the verifier's spawn and the store work of a loaded host.
            let other = tokio::time::timeout(std::time::Duration::from_secs(60), async {
                spawned.notified().await;
                let duplicate = host.advance_step(task.clone(), owner, true).await.unwrap();
                let claimed = host.advance_step("independent-b".into(), other_owner, true).await.unwrap();
                let copy = task.clone();
                let command_counts = host.executor.read(move |db| {
                    Ok(db.query_row("SELECT sum(type='NATIVE_COMMAND_STARTED'),sum(type='NATIVE_COMMAND_FINISHED')
                        FROM runtime_events WHERE task_id=?", [&copy], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?)
                }).unwrap().await.unwrap().unwrap();
                (duplicate, claimed, command_counts)
            }).await;
            std::fs::write(release, "").unwrap();
            other
        };
        let (verified, other) = tokio::join!(checking, concurrent);
        let (duplicate, claimed, counts) =
            other.expect("independent assignment blocked by the verifier");
        assert_eq!(duplicate["verificationRunning"], true, "{duplicate}");
        assert_eq!(
            claimed["assignments"][0]["node"], "independent",
            "{claimed}"
        );
        assert_eq!(
            counts,
            (1, 0),
            "the independent claim must precede the only verifier's exit"
        );
        assert_eq!(verified.unwrap()["recheck"], true);
        host.executor
            .read(move |db| {
                let pass: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events
                WHERE task_id=? AND type='VERIFICATION_PASSED'
                AND json_extract(payload_json,'$.checks[0].exit_code')=0)",
                    [&task],
                    |r| r.get(0),
                )?;
                assert!(pass, "the real verifier must finish successfully");
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }

    #[test]
    fn peer_witness_requires_matching_complete_receipt_and_checkout() {
        let files =
            std::collections::BTreeMap::from([("src/lib.rs".to_owned(), "hash".to_owned())]);
        let observed = Some((
            "refs/heads/main".to_owned(),
            "/project".to_owned(),
            "digest".to_owned(),
            files.clone(),
            files,
            Ok(Default::default()),
        ));
        let mut receipt = json!({"tool_call_ref":"r", "observed_checkout_digest":"digest", "observation":{
            "complete":true, "output_truncated":false, "exit_code":1}});
        let witness = matching_peer_witness(observed.clone(), observed.clone(), &receipt).unwrap();
        assert_eq!(witness["files"]["src/lib.rs"], "hash");
        let mut changed = observed.clone().unwrap();
        changed.0 = "refs/heads/other".into();
        assert!(matching_peer_witness(observed.clone(), Some(changed), &receipt).is_none());
        receipt["observation"]["output_truncated"] = json!(true);
        assert!(matching_peer_witness(observed.clone(), observed, &receipt).is_none());
    }

    #[test]
    fn cargo_reuse_requires_a_unique_source_bound_to_a_real_verification_intent() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_requests (
            task_id TEXT, actor TEXT, request_key TEXT, operation TEXT, result_json TEXT
        )",
        )
        .unwrap();
        let binary = "a".repeat(64);
        let old_source = "b".repeat(64);
        let new_source = "c".repeat(64);
        let mut old = json!({"argv":["cargo","test","--lib"],"cwd":"/fixture","owner_epoch":1,
        "run":"run1","revision":2,"tool_call_ref":"built","cargo_artifact":{
            "fresh":false,"private_target":false,"package":"fixture","target":null,
            "binary_sha256":binary,"binary_path":"debug/deps/fixture-cargo",
            "file_identity":"identity","observed_checkout_digest":old_source
        }});
        let mut current = old.clone();
        current["tool_call_ref"] = json!("current");
        current["cargo_artifact"]["fresh"] = json!(true);
        let insert = |actor: &str, key: &str, operation: &str, result: Value| {
            db.execute(
                "INSERT INTO runtime_requests VALUES('task',?,?,?,?)",
                (actor, key, operation, result.to_string()),
            )
            .unwrap();
        };
        insert(
            "native-verifier-output",
            "out1",
            "native_command_output",
            old.clone(),
        );
        assert!(prior_cargo_build(&db, "task", &current).unwrap().is_none());
        insert(
            "native-verifier",
            "run1",
            "native_verification_intent",
            json!({"revision":2,"digest":old_source}),
        );
        let prior = prior_cargo_build(&db, "task", &current).unwrap().unwrap();
        assert_eq!(prior.0, "built");
        assert!(!crate::native_cargo::stale(
            &current["cargo_artifact"],
            &prior.1
        ));
        current["cargo_artifact"]["observed_checkout_digest"] = json!(new_source);
        assert!(crate::native_cargo::stale(
            &current["cargo_artifact"],
            &prior.1
        ));
        old["run"] = json!("run2");
        old["tool_call_ref"] = json!("different_build");
        old["cargo_artifact"]["observed_checkout_digest"] = json!(new_source);
        insert(
            "native-verifier-output",
            "out2",
            "native_command_output",
            old,
        );
        insert(
            "native-verifier",
            "run2",
            "native_verification_intent",
            json!({"revision":2,"digest":new_source}),
        );
        assert!(prior_cargo_build(&db, "task", &current).unwrap().is_none());
    }
}

/// What one verification step left: an outcome recorded (passed, failed, or a
/// fresh review of changed bytes), or the runtime's own wait for the verifier's
/// environment with the time until its recheck.
pub(super) enum Verified {
    Recorded,
    Replanned,
    CheckoutBlocked,
    Waiting(std::time::Duration),
}

fn unix_now() -> CoreResult<f64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| CoreError::Refused("clock_unavailable"))?
        .as_secs_f64())
}

//! Runtime-owned progress. Models can submit plans/results, never certification.
//! Embedding calls advance after a settled turn and process wait, or after reopen.
use crate::{native_effects, native_sessions::NativeHost};
use cortex_core::{
    lifecycle::{self, completion, domain, review},
    ownership::{self, OwnerEpoch},
    ports::ProcessObservation,
    scheduler,
    store::documents::Publisher,
    CoreError, CoreResult, TaskState,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
struct WorkspaceScheduling(bool);
struct VerificationLease<'a> {
    running: &'a std::sync::Mutex<std::collections::HashSet<String>>,
    task: String,
}
impl Drop for VerificationLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut running) = self.running.lock() {
            running.remove(&self.task);
        }
    }
}
impl scheduler::SchedulingPolicy for WorkspaceScheduling {
    fn may_claim(&self, _: &rusqlite::Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }

    fn supports_assignment_worktrees(&self) -> bool {
        self.0
    }

    fn supports_review_worktrees(&self) -> bool {
        self.0
    }

    fn supports_shared_file_proposals(&self) -> bool {
        true
    }
}

async fn recv<T>(r: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    r.await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}
fn require_producer_outputs_tx(
    store: &cortex_core::Store,
    db: &rusqlite::Transaction<'_>,
    task: &str,
    completing: bool,
) -> CoreResult<bool> {
    let Some(issue) = cortex_core::deliverables::producer_issue(store, db, task, completing)?
    else {
        return Ok(true);
    };
    lifecycle::event_tx(db, task, "SPRINT_OUTPUT_REQUIRED", issue)?;
    const REASON: &str = "sprint_output_required";
    if !domain::return_to_coordinator_tx(db, task, REASON)? {
        domain::stop_tx(db, task, REASON)?;
    }
    Ok(false)
}

/// Shared by dispatch, recovery, refills and older retained blockers.
pub(crate) fn assignment_brief(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    node: &str,
    role: &str,
    objective: &str,
    scope_json: &str,
    stage: &str,
) -> CoreResult<Value> {
    let stage = if stage == lifecycle::outcome_review::STAGE {
        "review"
    } else {
        stage
    };
    let mut item = json!({"assignment_ref":assignment, "node":node, "role":role,
        "objective":objective, "scope":serde_json::from_str::<Value>(scope_json)?, "stage":stage});
    if stage == "review" {
        item["objective"] = json!(review::effective_review_objective(
            db, task, node, objective
        )?);
    }
    if let Value::Object(extra) =
        cortex_core::assignment_brief::extras(db, task, node, role, stage)?
    {
        item.as_object_mut().unwrap().extend(extra);
    }
    if stage == "execution" {
        if let Some(conflict) = lifecycle::shared_conflict::resolver_conflict(db, task, assignment)?
        {
            item["shared_conflict"] = conflict;
        }
        let paths =
            cortex_core::workspace::worktrees::assignments::shared_paths(db, task, assignment)?;
        if !paths.is_empty() {
            item["shared_files"] = json!({
                "paths": paths,
                "guidance": "An independent worker is assigned changes in these same files. Make precise edits to your own regions and preserve surrounding content and formatting. Runtime integration compares both changes with their common base. If the changes conflict, both checkout versions are retained for resolution."
            });
        }
    }
    if stage == "execution" {
        use cortex_core::scheduler::policy;
        let outgoing = policy::proposal_scope(db, task, assignment)?;
        if !outgoing.is_empty() {
            item["scope"] = json!(policy::effective_scope_tx(
                db,
                task,
                Some(assignment),
                scope_json
            )?);
            item["shared_file_proposals"] = json!({
                "files":outgoing,
                "guidance":"Continue your independent edits through project_edit or project_write. For the listed paths, use shared_file_coordination with propose_edit for each precise suggested edit. The current writer owns application.",
            });
        }
        let incoming = policy::incoming_proposal_paths(db, task, assignment)?;
        if !incoming.is_empty() {
            item["shared_file_responsibility"] = json!({
                "paths": incoming,
                "guidance": "Peers may submit precise changes for these paths while you continue your work. Read proposals with shared_file_coordination before publishing your result. Use take_responsibility for a proposal you will reconcile with your edits.",
            });
        }
    }
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    if stage == "execution" {
        // The node's own independent review requested changes: only this node runs again.
        if let Some(repair) = lifecycle::node_review::repair_context(db, task, revision, node)? {
            item["objective"] = json!(format!(
                "{objective}\n\n{}",
                repair["instruction"].as_str().unwrap_or_default()
            ));
            item["node_review_repair"] = repair;
        }
        if let Some(resume) = lifecycle::review::evidence_continuation(db, task, revision, node)? {
            item["objective"] = json!(format!(
                "Continue this assignment by supplying the exact evidence the independent reviewer requested. Read the previous result and the review first. If the requested evidence already exists, cite its retained receipt. Otherwise perform the exact requested action and report its observed outcome.\n{}",
                resume["action"].as_str().unwrap_or_default()
            ));
            item["review_evidence_continuation"] = json!({
                "previous_assignment": resume["previous_assignment"],
                "previous_report": resume["previous_report"],
                "review_report": resume["review_report"],
                "original_objective": objective,
                "findings": resume["findings"],
            });
        }
    }
    if let Some(mut contract) = cortex_core::deliverables::runtime_contract(db, task)? {
        if stage == "execution" {
            if let Some(owned) =
                cortex_core::deliverables::assigned_outputs(db, task, revision, node)?
            {
                contract["produces"] = serde_json::to_value(owned)?;
            }
        }
        item["sprint_deliverables"] = contract;
    }
    if let Some(checkpoint) =
        lifecycle::waits::dependency::continuation(db, task, revision, node, assignment)?
    {
        item["dependency_continuation"] = checkpoint;
    }
    if let Some(watch) =
        lifecycle::waits::external_job_watch::continuation(db, task, revision, node, assignment)?
    {
        item["external_job_watch_continuation"] = watch;
    }
    let retained_dependencies =
        lifecycle::waits::dependency::retained_results(db, task, revision, node, assignment)?;
    if !retained_dependencies.is_empty() {
        item["retained_dependency_results"] = json!(retained_dependencies);
    }
    if stage == "execution" {
        if let Some(checkpoint) =
            cortex_core::worker_checkpoint::continuation(db, task, revision, node)?
        {
            item["recovery_checkpoint"] = checkpoint;
        }
    }
    if let Some(answer) = lifecycle::obstacles::retry_decision_answer(db, task, node, revision)? {
        item["owner_decision_answer"] = json!(answer);
    }
    if let Some(brief) = lifecycle::obstacles::retry_decision_brief(db, task, node, revision)? {
        item["coordinator_decision_clarification"] = json!({
            "text":brief,
            "authority":"Clarification only. The original assignment boundaries, owner restrictions and all explicit consent requirements still apply."
        });
    }
    Ok(item)
}
/// Replace a review packet's predecessor list with the bounded split the result
/// check enforces: `predecessor_reports` (required, each to its last page),
/// `optional_reports` (with `optional_reports_more` when clipped) and
/// `unavailable_reports`, plus the rule that tells the reviewer which is which.
pub(crate) fn review_reading(
    db: &rusqlite::Connection,
    task: &str,
    node: &str,
    packet: &mut Value,
) -> CoreResult<()> {
    let split = cortex_core::assignment_brief::review_reports(db, task, node)?;
    packet["predecessor_reports"] = split["required"].clone();
    packet["optional_reports"] = split["optional"].clone();
    if let Some(more) = split.get("optional_more") {
        packet["optional_reports_more"] = more.clone();
    }
    if split["unavailable"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        packet["unavailable_reports"] = split["unavailable"].clone();
    }
    packet["predecessor_reading"] = json!(cortex_core::assignment_brief::REVIEW_READING_RULE);
    Ok(())
}
enum RetryBatch {
    Active {
        preserved_wait: bool,
        restart_question: bool,
    },
    Paused,
}

fn retry_stopped_workers(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<RetryBatch> {
    use lifecycle::transition::worker_retry::{RetrySnapshot, WorkerCommand};

    lifecycle::waits::dependency::park_settled(db, task, None)?;
    lifecycle::waits::external_job_watch::park_settled(db, task, None)?;
    lifecycle::waits::cancel_lost_tx(db, task)?;
    let now = cortex_core::now();
    let mut preserved_wait = false;
    let mut restart_question = false;
    let mut snapshot = RetrySnapshot::default();
    for mut wait in lifecycle::waits::projection_tx(db, task)? {
        if let (Some(assignment), Some(attempt)) =
            (wait["assignment_ref"].as_str(), wait["attempt_id"].as_str())
        {
            let decision = lifecycle::waits::restart_question_decision(db, &wait)?;
            if snapshot.observe(assignment, attempt, decision) {
                continue;
            }
        }
        if wait["status"] == "open" && wait["continuation_required"] == true {
            // The prior worker session is gone. Reuse the normal access policy
            // and backoff so a saved reservation can reach ready.
            scheduler::policy::poll_access_tx(db, &mut wait, &now)?;
            preserved_wait |= wait["status"] == "open";
        }
    }
    let stopped = db
        .prepare(
            "SELECT n.assignment_ref,p.attempt_id FROM runtime_nodes n
        JOIN runtime_tasks t USING(task_id)
        JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
        WHERE n.task_id=? AND n.revision=t.revision AND n.status='running' AND n.result_json IS NULL
        AND p.status='terminated' ORDER BY n.node_id,n.assignment_ref",
        )?
        .query_map([task], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (assignment, attempt) in stopped {
        // Protect the current question from sibling failure through the
        // first eligible claim. An answer cannot bypass receipt settlement.
        match snapshot.reconcile_stopped_worker(&assignment, &attempt) {
            WorkerCommand::WaitForOwner => {
                restart_question = true;
                preserved_wait = true;
                continue;
            }
            WorkerCommand::RecoverAnswered => restart_question = true,
            WorkerCommand::RetryLost => {}
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| CoreError::Refused("clock_unavailable"))?
            .as_secs_f64();
        match scheduler::retry::retry_lost_tx(
            db,
            task,
            &scheduler::retry::RetryObservation {
                assignment: &assignment,
                attempt: Some(&attempt),
                process: ProcessObservation::ConfirmedExited,
                now,
                window: crate::native_runtime::retry_window(),
            },
        ) {
            // This refusal precedes any retry mutation; other stopped siblings
            // can still continue in the same transaction.
            Err(error) if error.code() == "worker_wait_not_ready" => preserved_wait = true,
            Err(error)
                if error.code() == "worker_retry_limit"
                    || lifecycle::automatic::route_blocked(error.code()) =>
            {
                if !scheduler::retry::fail_parallel_claim_tx(
                    db,
                    task,
                    domain::task_tx(db, task)?.1,
                    &assignment,
                    error.code(),
                )? {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
            // Exhaustion can pause the entire task. Commit the retry and
            // report before attempting another sibling under a stale phase.
            Ok(()) if domain::task_tx(db, task)?.0 == TaskState::Paused => {
                return Ok(RetryBatch::Paused);
            }
            Ok(()) => {}
        }
    }
    Ok(RetryBatch::Active {
        preserved_wait,
        restart_question,
    })
}

#[derive(PartialEq)]
enum ExecutionPreparation {
    Ready,
    Inactive,
    /// A completed copy is not settled yet (process or custody evidence pending).
    CheckoutWait,
    /// A completed copy's transfer waits for a destination another holder uses (the
    /// repository lock, a sprint peer that goes first, another task's writer). Nothing
    /// was applied; the copy stays bound and only its dependents wait.
    CheckoutBusy,
}

impl ExecutionPreparation {
    fn waits(&self) -> bool {
        matches!(self, Self::CheckoutWait | Self::CheckoutBusy)
    }
}

fn prepare_execution(
    store: &cortex_core::Store,
    machine_state: Option<&std::path::Path>,
    task: &str,
    owner: &OwnerEpoch,
    expected_revision: Option<i64>,
) -> CoreResult<ExecutionPreparation> {
    let current = store.read(|db| {
        ownership::check_tx(db, task, owner)?;
        let (state, revision) = domain::task_tx(db, task)?;
        Ok(state == TaskState::Executing
            && expected_revision.is_none_or(|expected| expected == revision)
            && !lifecycle::automatic::held(db, task)?)
    })?;
    if !current {
        return Ok(ExecutionPreparation::Inactive);
    }
    match crate::machine::settle_assignment_checkouts(store, machine_state, task, owner) {
        Ok(()) => Ok(ExecutionPreparation::Ready),
        Err(error) if error.code() == "assignment_worktree_target_busy" => {
            Ok(ExecutionPreparation::CheckoutBusy)
        }
        Err(error) if error.code() == "assignment_worktree_not_settled" => {
            Ok(ExecutionPreparation::CheckoutWait)
        }
        Err(error) => Err(error),
    }
}

fn claim_ready(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    scheduling: WorkspaceScheduling,
) -> CoreResult<Vec<String>> {
    scheduler::claim_ready_tx(db, task, owner, "native-host", &scheduling)
}

impl NativeHost {
    /// Claim only newly-ready execution nodes after one worker releases a slot.
    /// Settle isolated predecessors first, then claim using the ordinary
    /// scheduling policy while the sibling turns continue.
    pub(super) async fn refill_execution(
        &self,
        t: String,
        o: OwnerEpoch,
        expected_revision: i64,
    ) -> CoreResult<Vec<Value>> {
        #[cfg(test)]
        if self
            .refill_busy_faults
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok()
        {
            return Err(CoreError::Refused("busy"));
        }
        let _driver = self.driver.lock().await;
        let machine_state = self.workspace_state.clone();
        let scheduling = WorkspaceScheduling(machine_state.is_some());
        let task = t.clone();
        let owner = o.clone();
        let preparation = {
            let (task, owner) = (t.clone(), o.clone());
            recv(self.executor.publication(move |store| {
                prepare_execution(
                    store,
                    machine_state.as_deref(),
                    &task,
                    &owner,
                    Some(expected_revision),
                )
            })?)
            .await?
        };
        if preparation == ExecutionPreparation::Inactive {
            return Ok(Vec::new());
        }
        if preparation == ExecutionPreparation::Ready {
            self.drive_ready_outcomes(&task, &owner).await?;
        }
        let mut assignments = recv(self.executor.publication(move |store| {
            // A temporarily blocked checkout cannot release its dependents.
            // The common claim policy can still admit independent siblings.
            store.write(|db| {
                ownership::check_tx(db, &t, &o)?;
                let (state, revision) = domain::task_tx(db, &t)?;
                if state != TaskState::Executing || revision != expected_revision
                    || lifecycle::automatic::held(db, &t)?
                {
                    return Ok(Vec::new());
                }
                cortex_core::deliverables::continue_tx(store, db, &t)?;
                let RetryBatch::Active { restart_question, .. } = retry_stopped_workers(db, &t)? else {
                    return Ok(Vec::new());
                };
                // Publish localized obstacle state even when owner steering prevents a
                // refill; only the next claim must wait for that steering boundary.
                lifecycle::obstacles::classify_failed_tx(db, &t)?;
                if !lifecycle::steering::pending(db, &t)?.is_empty() {
                    return Ok(Vec::new());
                }
                lifecycle::obstacles::retry_unblocked_tx(db, &t)?;
                let localized = lifecycle::obstacles::has_local_handoff_failure(db, &t)?;
                if localized && !restart_question {
                    lifecycle::obstacles::return_handoff_to_coordinator_tx(db, &t)?;
                }
                // A failed producer holds its dependents. Native scheduling
                // still admits independent work during the current batch.
                lifecycle::outcome_review::queue_tx(db, &t)?;
                let claimed = claim_ready(db, &t, &o, scheduling)?;
                if !claimed.is_empty() {
                    lifecycle::progress::spend_tx(db, &t, lifecycle::progress::PROGRESS_BUDGET)?;
                }
                let mut assignments = Vec::new();
                for assignment_ref in claimed {
                    let (node, role, objective, scope, stage): (String, String, String, String, String) = db.query_row(
                        "SELECT node_id,role,objective,scope_json,stage FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=? AND status='running'",
                        (&t, revision, &assignment_ref),
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )?;
                    assignments.push(assignment_brief(db, &t, &assignment_ref, &node, &role, &objective, &scope, &stage)?);
                }
                Ok(assignments)
            })
        })?)
        .await?;
        for item in &mut assignments {
            if item["stage"] != "review" {
                continue;
            }
            let node = item["node"]
                .as_str()
                .ok_or(CoreError::Refused("review_assignment_unavailable"))?;
            let assignment = item["assignment_ref"]
                .as_str()
                .ok_or(CoreError::Refused("review_assignment_unavailable"))?;
            if let Some(packet) = self
                .prepare_review_packet(&task, &owner, expected_revision, node, assignment)
                .await?
            {
                item["review_packet"] = packet;
            }
        }
        assignments.retain(|item| item["stage"] != "review" || item["review_packet"].is_object());
        Ok(assignments)
    }

    #[cfg(test)]
    pub(super) fn set_refill_busy_faults(&self, count: usize) {
        self.refill_busy_faults
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }
    /// Serialized host driver. Returns durable dispatch descriptions or a stopped
    /// state; never starts/replays an ambiguous process. No model-callable route.
    pub async fn advance(&self, task: String, owner: OwnerEpoch) -> CoreResult<Value> {
        self.advance_step(task, owner, false).await
    }
    /// `advance`; with `recheck_after_verification` a passed verification returns
    /// `{"recheck":true}` instead of reconciling at once, so the caller can take the
    /// owner's queued messages at that boundary first.
    pub async fn advance_step(
        &self,
        task: String,
        owner: OwnerEpoch,
        recheck_after_verification: bool,
    ) -> CoreResult<Value> {
        let mut driver = self.driver.lock().await;
        let mut observe_execution = false;
        let review_worktrees = self.workspace_state.is_some();
        for _ in 0..8 {
            let t = task.clone();
            let o = owner.clone();
            let state = recv(self.executor.publication(move |store| {
                store.write(|db| {
                    ownership::check_tx(db, &t, &o)?;
                    let (state, revision) = domain::task_tx(db, &t)?;
                    scheduler::policy::peer_yield::reconcile_tx(db, &t)?;
                    scheduler::policy::peer_task_wait::reconcile_tx(db, &t)?;
                    let peer_task_wait = state == TaskState::Executing
                        && scheduler::policy::peer_task_wait::held(db, &t)?;
                    let peer_hold = state == TaskState::Executing
                        && scheduler::policy::peer_yield::held(db, &t)?;
                    if !peer_hold
                        && !peer_task_wait
                        && matches!(
                            state,
                            TaskState::PlanReady
                                | TaskState::Executing
                                | TaskState::Reviewing
                                | TaskState::Verifying
                                | TaskState::Reconciling
                                | TaskState::AnswerReady
                        )
                    {
                        cortex_core::deliverables::continue_tx(store, db, &t)?;
                    }
                    let waiting = matches!(state, TaskState::Reviewing | TaskState::Verifying)
                        && scheduler::policy::review_writer_tx(db, &t)?.is_some()
                        && (state == TaskState::Verifying || !review_worktrees
                            || !scheduler::policy::review_snapshot_candidate(db, &t)?);
                    let waiting = waiting
                        || (matches!(state, TaskState::Reconciling | TaskState::AnswerReady)
                            && scheduler::policy::snapshot_verification_only(db, &t)?
                            && scheduler::policy::review_writer_tx(db, &t)?.is_some());
                    Ok((
                        state,
                        revision,
                        state == TaskState::PlanReady
                            && lifecycle::reconciliation::investigation_only(db, &t)?
                            && !cortex_core::workspace::worktrees::assignments::needs_execution_recovery(db, &t, revision)?,
                        state == TaskState::Executing
                            && completion::needs_write_baseline(db, &t, revision)?,
                        lifecycle::automatic::held(db, &t)?,
                        waiting,
                        peer_hold,
                        peer_task_wait,
                    ))
                })
            })?)
            .await?;
            let (
                state,
                revision,
                defer_read_only,
                write_baseline,
                automatic_hold,
                waiting,
                peer_hold,
                peer_task_wait,
            ) = state;
            if peer_task_wait {
                return Ok(
                    json!({"state":state,"revision":revision,"assignments":[],"peerTaskWait":true}),
                );
            }
            if peer_hold {
                return Ok(
                    json!({"state":state,"revision":revision,"assignments":[],"peerYieldHold":true}),
                );
            }
            if waiting {
                return Ok(json!({"state":state,"assignments":[],"writeConflict":true}));
            }
            if automatic_hold {
                return Ok(json!({"state":state,"assignments":[],"automaticHold":true}));
            }
            if matches!(state, TaskState::Planning | TaskState::Reconciling) {
                let t = task.clone();
                let o = owner.clone();
                let machine_state = self.workspace_state.clone();
                let settlement = recv(self.executor.publication(move |store| {
                    use cortex_core::workspace::worktrees::assignments;
                    if !store.read(|db| {
                        Ok(assignments::required_disposition(db, &t)?
                            || assignments::has_interrupted_integration(db, &t)?)
                    })? {
                        return Ok(None);
                    }
                    let result = crate::machine::settle_assignment_checkouts(
                        store,
                        machine_state.as_deref(),
                        &t,
                        &o,
                    );
                    match result {
                        Ok(()) => store.read(|db| {
                            let (current, _) = domain::task_tx(db, &t)?;
                            Ok(Some((
                                current,
                                assignments::required_disposition(db, &t)?
                                    || assignments::has_interrupted_integration(db, &t)?,
                            )))
                        }),
                        Err(error)
                            if matches!(
                                error.code(),
                                "assignment_worktree_target_busy"
                                    | "assignment_worktree_not_settled"
                            ) =>
                        {
                            Ok(Some((state, true)))
                        }
                        Err(error) => Err(error),
                    }
                })?)
                .await?;
                if let Some((current, waiting)) = settlement {
                    if current != state || waiting {
                        return Ok(json!({"state":current,"revision":revision,"assignments":[],
                            "checkoutWait":waiting && current == state}));
                    }
                }
            }
            if state == TaskState::Reconciling {
                self.drive_ready_outcomes(&task, &owner).await?;
            }
            match state {
                TaskState::PlanReady | TaskState::Executing | TaskState::Reviewing => {
                    let mut checkout_wait = false;
                    let mut checkout_busy = false;
                    if state == TaskState::Executing {
                        let t = task.clone();
                        let o = owner.clone();
                        let machine_state = self.workspace_state.clone();
                        let settled = recv(self.executor.publication(move |store| {
                            prepare_execution(store, machine_state.as_deref(), &t, &o, None)
                        })?)
                        .await?;
                        if settled == ExecutionPreparation::Inactive {
                            continue;
                        }
                        // A resolver unblocks the checkout barrier itself. Publish its
                        // coordinator turn even when ordinary checkout work is still waiting.
                        let t = task.clone();
                        let pending = recv(
                            self.executor
                                .read(move |db| lifecycle::shared_conflict::pending(db, &t))?,
                        )
                        .await?;
                        if let Some(conflict) = pending {
                            return Ok(
                                json!({"state":state,"revision":revision,"assignments":[],"sharedConflict":conflict}),
                            );
                        }
                        checkout_wait = settled.waits();
                        checkout_busy = settled == ExecutionPreparation::CheckoutBusy;
                        if !checkout_wait {
                            self.drive_ready_outcomes(&task, &owner).await?;
                        }
                    }
                    let checkout = self.execution_checkout(&task, &owner).await?;
                    let (mut e, baseline_manifest) = if (state == TaskState::PlanReady
                        && !defer_read_only)
                        || write_baseline
                        || (state == TaskState::Executing && observe_execution)
                    {
                        native_effects::observe_manifest(checkout.path().to_owned()).await?
                    } else {
                        (completion::EvidenceSnapshot::default(), None)
                    };
                    e.checkout_evidence = checkout.evidence(owner.epoch);
                    let t = task.clone();
                    let o = owner.clone();
                    let scheduling = WorkspaceScheduling(self.workspace_state.is_some());
                    let step=recv(self.executor.publication(move |store| store.write(|db| {
                        ownership::check_tx(db,&t,&o)?;
                        if domain::task_tx(db,&t)?!=(state,revision){return Err(CoreError::Refused("native_state_changed"));}
                        scheduler::policy::peer_yield::reconcile_tx(db, &t)?;
                        scheduler::policy::peer_task_wait::reconcile_tx(db, &t)?;
                        if state == TaskState::Executing && scheduler::policy::peer_task_wait::held(db, &t)? {
                            return Ok(json!({"state":state,"revision":revision,"assignments":[],"peerTaskWait":true}));
                        }
                        if state == TaskState::Executing && scheduler::policy::peer_yield::held(db, &t)? {
                            return Ok(json!({"state":state,"revision":revision,"assignments":[],"peerYieldHold":true}));
                        }
                        cortex_core::deliverables::continue_tx(store, db, &t)?;
                        let RetryBatch::Active { preserved_wait, restart_question } = retry_stopped_workers(db, &t)? else {
                            return Ok(json!({"continue":true}));
                        };
                        let active:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND kind=\'worker\' AND state!=\'released\')",[&t],|r|r.get(0))?;
                        use cortex_core::workspace::worktrees::assignments as checkouts;
                        let checkout_decision = state == TaskState::Executing
                            && (checkouts::pending_disposition(db, &t)?
                                || checkouts::required_disposition(db, &t)?);
                        if !active && !restart_question && !checkout_wait && !checkout_decision
                            && domain::resume_deferred_replan_tx(db, &t)? {
                            return Ok(json!({"continue":true}));
                        }
                        // Sample before either claim pass. A retry expiring during
                        // admission must still wake the driver if it was skipped.
                        let claim_started = scheduler::policy::NativePolicy::default().now_seconds;
                        match state{
                            TaskState::PlanReady=>{
                                // An owner message that arrived during the planning turn applies
                                // before the plan starts: back to the coordinator with it.
                                if lifecycle::steering::apply_pending_tx(db,&t)? {return Ok(json!({"continue":true}));}
                                let recovering = completion::begin_checkout_recovery_tx(db,&t,&e)?;
                                if !recovering && defer_read_only {
                                    completion::defer_read_only_baseline_tx(db,&t,&e)?;
                                } else if !recovering {
                                    completion::execution_baseline_tx(db,&t,&e)?;
                                }
                                if let (Some(digest),Some(manifest))=(e.project_digest.as_deref(),baseline_manifest.as_ref()){lifecycle::reconciliation::record_baseline_manifest_tx(db,&t,digest,manifest)?;}
                                if recovering {return Ok(json!({"continue":true}));}
                            },
                            TaskState::Executing=>{
                                // The scheduler checks exact scopes and dependencies when claiming
                                // independent work. Failure routing and review still need settlement.
                                let settlement_pending = checkout_wait || checkout_decision;
                                // A failed node is decided without waiting for a transfer that
                                // only waits for a busy destination: that copy stays bound and
                                // transfers on a later pass whatever the decision is. Only an
                                // owner disposition, unsettled custody evidence or this task's
                                // own interrupted transfer holds the failure route.
                                let failure_held = checkout_decision
                                    || (checkout_wait && !checkout_busy)
                                    || checkouts::has_interrupted_integration(db, &t)?;
                                if let Some(conflict) = cortex_core::workspace::worktrees::assignments::active_conflict(db, &t)? {
                                    let id = conflict["conflict_id"].as_str().ok_or(CoreError::Refused("invalid_shared_conflict"))?;
                                    let node = lifecycle::shared_conflict::designated_node(db, &t, id)?
                                        .ok_or(CoreError::Refused("shared_conflict_assignment_missing"))?;
                                    let status: String = db.query_row(
                                        "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                                        (&t, revision, &node), |row| row.get(0),
                                    )?;
                                    if matches!(status.as_str(), "failed" | "cancelled") {
                                        return Err(CoreError::Refused("shared_conflict_resolution_failed"));
                                    }
                                    if status == "completed" {
                                        return Ok(json!({"state":state,"revision":revision,"assignments":[],"obstacleWait":true}));
                                    }
                                }

                                if write_baseline && completion::needs_write_baseline(db,&t,revision)? {
                                    completion::record_write_baseline_tx(db,&t,&e)?;
                                }
                                // Each failed node is classified once. Access, an outage or an
                                // owner decision parks it (its dependents wait, siblings run); a
                                // resolved access action or ended outage retries it at once. Only
                                // an unparked (technical) failure takes the coordinator route.
                                lifecycle::obstacles::classify_failed_tx(db,&t)?;
                                lifecycle::obstacles::retry_unblocked_tx(db,&t)?;
                                let failed=lifecycle::obstacles::unparked_failure(db,&t)?;
                                lifecycle::outcome_review::queue_tx(db, &t)?;
                                let unfinished:bool=db.query_row(
                                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id) WHERE n.task_id=? AND n.revision=t.revision AND n.status!='completed' AND (n.stage!='outcome_review' OR n.status IN ('pending','running')))",
                                     [&t],|r|r.get(0))?;
                                // Do not abandon an unresolved decision or its pending
                                // question when a different node fails or is stopped.
                                // The current graph remains claimable until the decision settles.
                                let coordinator_stopped = domain::coordinator_stop_pending(db, &t)?;
                                let owner_stopped = !failed && !active && domain::owner_stopped_work_is_idle_tx(db, &t)?;
                                if coordinator_stopped && !active {
                                    let reason = "worker_stopped_by_coordinator";
                                    if !domain::return_to_coordinator_tx(db, &t, reason)? {
                                        domain::stop_tx(db, &t, reason)?;
                                    }
                                } else if !restart_question && failed && lifecycle::obstacles::has_local_handoff_failure(db,&t)? {
                                    lifecycle::obstacles::return_handoff_to_coordinator_tx(db, &t)?;
                                } else if !restart_question && !active && (failed || owner_stopped) && !failure_held {
                                    let parked = lifecycle::obstacles::parked(db, &t)?;
                                    let refusal = failed && lifecycle::obstacles::unparked_failures_are_worker_refusals(db, &t)?;
                                    // A failed producer holds its dependents. Drain
                                    // independent work, including unprovisioned claims
                                    // and timed retries, before retiring this graph.
                                    let independent = failed && (
                                        preserved_wait
                                        || db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes
                                            WHERE task_id=? AND revision=? AND status='running')",
                                            (&t, revision), |r|r.get::<_,bool>(0))?
                                        || !claim_ready(db, &t, &o, scheduling)?.is_empty()
                                        || scheduler::policy::ready_retry_deadline_tx(db, &t, revision, "execution", claim_started)?.is_some()
                                        || scheduler::policy::write_conflict_tx(db, &t)?.is_some()
                                        || lifecycle::waits::external_job_watch::parked(db, &t)?
                                        || lifecycle::waits::dependency::decision_stalled(db, &t)?
                                    );
                                    if !independent && !parked.iter().any(|(_, class, _)| class == lifecycle::obstacles::OWNER_DECISION) {
                                        if refusal {
                                            match lifecycle::automatic::settle_unknown_effects_tx(db, &t) {
                                                Ok(_) => {}
                                                Err(error) if error.code() == "native_command_outcome_pending" => {
                                                    return Ok(json!({"state":state,"assignments":[],"obstacleWait":true}));
                                                }
                                                Err(error) => return Err(error),
                                            }
                                        }
                                        // Restore the original worker-local stop only
                                        // while its exact failed claim is still current.
                                        let deferred: Option<String> = db.query_row(
                                            "SELECT json_extract(e.payload_json,'$.reason')
                                             FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
                                               AND n.revision=?2 AND n.status='failed'
                                               AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
                                             WHERE e.task_id=?1 AND e.type='WORKER_FAILED' AND e.actor='runtime'
                                               AND json_extract(e.payload_json,'$.revision')=?2
                                               AND json_extract(e.payload_json,'$.deferred_handoff')=1
                                             ORDER BY e.id DESC LIMIT 1",(&t,revision),|r|r.get(0)
                                        ).optional()?;
                                        let reason = if refusal { "worker_refusal" } else if failed { deferred.as_deref().unwrap_or("worker_failed") } else { "worker_stopped_by_owner" };
                                        if lifecycle::automatic::route_blocked(reason) || reason == "worker_retry_limit" {
                                            lifecycle::event_tx(db, &t, "NATIVE_DRIVER_STOPPED", json!({"reason":reason}))?;
                                            domain::stop_tx(db, &t, reason)?;
                                        } else if !domain::return_to_coordinator_tx(db, &t, reason)? {
                                            domain::stop_tx(db, &t, reason)?;
                                        }
                                    }
                                }
                                else if !unfinished&&!active{
                                    if !settlement_pending {
                                        if review::outside_plan_decision(db, &t)?.is_some_and(|d| d != review::OutsidePlanDecision::Settled) {
                                            return Ok(json!({"state":state,"assignments":[],"obstacleWait":true}));
                                        }
                                        if scheduler::policy::review_writer_tx(db,&t)?.is_some()
                                            && (!review_worktrees || !scheduler::policy::review_snapshot_candidate(db, &t)?)
                                        {
                                            return Ok(json!({"state":state,"assignments":[],"writeConflict":true}));
                                        }
                                        if !observe_execution {
                                            return Ok(json!({"observeExecution":true}));
                                        }
                                        if !require_producer_outputs_tx(store, db, &t, false)? {
                                            return Ok(json!({"continue":true}));
                                        }
                                        completion::add_review_tx(db,&t,&e)?;
                                    }
                                }
                            },
                            TaskState::Reviewing=>{
                                if scheduler::policy::review_writer_tx(db,&t)?.is_some()
                                    && (!review_worktrees || !scheduler::policy::review_snapshot_candidate(db, &t)?)
                                {
                                    return Ok(json!({"state":state,"assignments":[],"writeConflict":true}));
                                }
                                // A parallel review is one gate.  Do not let the
                                // newest row hide a failed slice (or a pending
                                // sibling); the group must settle as a whole.
                                let review_status:String=db.query_row("WITH latest AS (
                                    SELECT node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                                    WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review'
                                    ORDER BY n.rowid DESC LIMIT 1
                                ), group_id AS (
                                    SELECT json_extract(e.payload_json,'$.slice_group') AS id
                                    FROM runtime_events e, latest
                                    WHERE e.task_id=? AND e.type='REVIEW_RERUN'
                                      AND json_extract(e.payload_json,'$.rerun')=latest.node_id
                                    ORDER BY e.id DESC LIMIT 1
                                ), members AS (
                                    SELECT n.status FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                                    WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review'
                                      AND (n.node_id=(SELECT node_id FROM latest)
                                        OR (json_type((SELECT id FROM group_id))='text' AND EXISTS(
                                          SELECT 1 FROM runtime_events e
                                          WHERE e.task_id=n.task_id AND e.type='REVIEW_RERUN'
                                            AND json_extract(e.payload_json,'$.rerun')=n.node_id
                                            AND json_extract(e.payload_json,'$.slice_group')=(SELECT id FROM group_id)
                                            AND e.id=(SELECT max(e2.id) FROM runtime_events e2
                                              WHERE e2.task_id=e.task_id AND e2.type='REVIEW_RERUN'
                                                AND json_extract(e2.payload_json,'$.rerun')=n.node_id
                                                AND json_extract(e2.payload_json,'$.slice_group')=(SELECT id FROM group_id))
                                        )))
                                ) SELECT CASE
                                    WHEN EXISTS(SELECT 1 FROM members WHERE status IN ('pending','running')) THEN 'pending'
                                    WHEN EXISTS(SELECT 1 FROM members WHERE status='failed') THEN 'failed'
                                    WHEN EXISTS(SELECT 1 FROM members WHERE status='cancelled') THEN 'cancelled'
                                    WHEN EXISTS(SELECT 1 FROM members WHERE status='completed') THEN 'completed'
                                    ELSE 'missing' END",(&t,&t,&t),|r|r.get(0))?;
                                if !active && !restart_question {
                                    if review_status=="completed"{review::advance_tx(db,&t)?;}
                                    else if review_status=="failed"{
                                        if lifecycle::obstacles::retry_review_diagnostic_tx(db,&t)? {
                                            return Ok(json!({"continue":true}));
                                        }
                                        if lifecycle::obstacles::park_failed_review_tx(db,&t)? {
                                            if !lifecycle::obstacles::retry_unblocked_tx(db,&t)?.is_empty() {
                                                // A pending review reserves the checkout again. Observe its
                                                // new manifest only after that reservation is committed.
                                                return Ok(json!({"continue":true}));
                                            }
                                        } else { domain::stop_tx(db,&t,"review_blocked")?; }
                                    }
                                    // An owner-stopped reviewer is not a dead end either.
                                    else if review_status=="cancelled"&&domain::owner_stop_unhandled_tx(db,&t)?&&!domain::return_to_coordinator_tx(db,&t,"worker_stopped_by_owner")?{domain::stop_tx(db,&t,"worker_stopped_by_owner")?;}
                                }
                            },_=>unreachable!()
                        }
                        let (current, revision)=domain::task_tx(db,&t)?;
                        if !matches!(current,TaskState::Executing|TaskState::Reviewing){return Ok(json!({"continue":true}));}
                        claim_ready(db, &t, &o, scheduling)?;
                        let rows=db.prepare("SELECT n.assignment_ref,n.node_id,n.role,n.objective,n.scope_json,n.stage FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                            WHERE n.task_id=? AND n.revision=t.revision AND n.status='running'
                            AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref)
                            ORDER BY (SELECT e.id FROM runtime_events e
                                WHERE e.task_id=n.task_id AND e.type='ASSIGNMENT_CREATED'
                                AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
                                ORDER BY e.id DESC LIMIT 1), n.rowid")?
                            .query_map([&t],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?)))?
                            .collect::<Result<Vec<_>,_>>()?;
                        let mut assignments=Vec::new();
                        for (a,node,role,objective,scope,stage) in rows{
                            let item=assignment_brief(db,&t,&a,&node,&role,&objective,&scope,&stage)?;
                            if stage=="review" && lifecycle::sprint_impact::is_revision_review(&node) {
                                // A sprint revision judges an immutable proposal, not the
                                // checkout. Its empty task-file binding tolerates unrelated edits.
                                let bound:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED' AND json_extract(payload_json,'$.assignment_ref')=?)",
                                    (&t,&a),|r|r.get(0))?;
                                if !bound {
                                    lifecycle::event_tx(db,&t,"REVIEW_PACKET",json!({"assignment_ref":a,"node":node,
                                        "packet":{"changed_files":{"files":[],"complete":true,"attribution_complete":true}},
                                        "binding":{"kind":"task_files","paths":[]}}))?;
                                    completion::start_review_tx(db,&t,&a,&e)?;
                                }
                            }
                            assignments.push(item);
                        }
                        // Keep the stage and graph intact while the driver waits.
                        let retry_at = if assignments.is_empty() {
                            let stage = if current == TaskState::Executing { "execution" } else { "review" };
                            scheduler::policy::ready_retry_deadline_tx(db, &t, revision, stage, claim_started)?
                        } else { None };
                        if assignments.is_empty() && !active && !lifecycle::obstacles::parked(db,&t)?.is_empty() {
                            return Ok(json!({"state":current,"revision":revision,"assignments":[],"obstacleWait":true,"retryNotBefore":retry_at}));
                        }
                        if assignments.is_empty() && lifecycle::waits::external_job_watch::parked(db, &t)? {
                            // A parked external-job watch has no live session; the runtime's
                            // own prober wakes it.
                            return Ok(json!({"state":current,"revision":revision,"assignments":[],"jobWatchWait":true}));
                        }
                        if assignments.is_empty() && lifecycle::waits::dependency::decision_stalled(db, &t)? {
                            return Ok(json!({"state":current,"revision":revision,"assignments":[],"dependencyDecisionWait":true}));
                        }
                        if assignments.is_empty() && preserved_wait {
                            return Ok(json!({"state":current,"revision":revision,"assignments":[],"preservedWait":true}));
                        }
                        if assignments.is_empty() && (checkout_wait || checkout_decision) {
                            return Ok(json!({"state":current,"revision":revision,"assignments":[],
                                "checkoutWait":true,"checkoutDecisionWait":!checkout_wait,
                                "retryNotBefore":retry_at}));
                        }
                        let conflict = assignments.is_empty() && scheduler::policy::write_conflict_tx(db,&t)?.is_some();
                        if assignments.is_empty() && !active && !conflict && retry_at.is_none()
                            && scheduler::retry::route_exhausted_tx(db, &t)? {
                            return Ok(json!({"continue":true}));
                        }
                        Ok(json!({"state":current,"revision":revision,"assignments":assignments,"writeConflict":conflict,"retryNotBefore":retry_at}))
                    }))?).await?;
                    if step["observeExecution"] == true {
                        observe_execution = true;
                        continue;
                    }
                    observe_execution = false;
                    if step["continue"] == true {
                        continue;
                    }
                    let mut step = step;
                    let revision = step["revision"].as_i64();
                    if let Some(items) = step["assignments"].as_array_mut() {
                        let mut retry = false;
                        for item in items {
                            if item["stage"] != "review" {
                                continue;
                            }
                            let (Some(revision), Some(node), Some(assignment)) = (
                                revision,
                                item["node"].as_str(),
                                item["assignment_ref"].as_str(),
                            ) else {
                                return Err(CoreError::Refused("review_assignment_unavailable"));
                            };
                            if lifecycle::sprint_impact::is_revision_review(node) {
                                continue;
                            }
                            let Some(packet) = self
                                .prepare_review_packet(&task, &owner, revision, node, assignment)
                                .await?
                            else {
                                retry = true;
                                break;
                            };
                            item["review_packet"] = packet;
                        }
                        if retry {
                            continue;
                        }
                    }
                    return Ok(step);
                }
                TaskState::Verifying => {
                    // The VERIFYING state reserves the checkout against conflicting writers.
                    // This lease prevents a second driver from resuming the same task's intent.
                    {
                        let mut running = self
                            .verification_running
                            .lock()
                            .map_err(|_| CoreError::Refused("verification_guard_unavailable"))?;
                        if !running.insert(task.clone()) {
                            return Ok(
                                json!({"state":"VERIFYING","assignments":[],"verificationRunning":true}),
                            );
                        }
                    }
                    let lease = VerificationLease {
                        running: &self.verification_running,
                        task: task.clone(),
                    };
                    let t = task.clone();
                    let o = owner.clone();
                    let outputs_ready = recv(self.executor.publication(move |store| {
                        store.write(|db| {
                            ownership::check_tx(db, &t, &o)?;
                            if domain::task_tx(db, &t)? != (TaskState::Verifying, revision) {
                                return Ok(false);
                            }
                            require_producer_outputs_tx(store, db, &t, false)
                        })
                    })?)
                    .await?;
                    if !outputs_ready {
                        continue;
                    }
                    drop(driver);
                    let verified = self.verify_plan(&task, &owner, revision).await;
                    drop(lease);
                    driver = self.driver.lock().await;
                    let verified = verified?;
                    if matches!(verified, Verified::CheckoutBlocked) {
                        return Ok(
                            json!({"state":"VERIFYING","assignments":[],"writeConflict":true}),
                        );
                    }
                    if let Verified::Waiting(left) = verified {
                        // The runtime's own wait for the verifier's environment: no
                        // model call. The progress loop comes back after a short pause
                        // (and takes owner messages meanwhile); other callers decide.
                        drop(driver);
                        if recheck_after_verification {
                            tokio::time::sleep(left.min(std::time::Duration::from_secs(5))).await;
                        }
                        return Ok(
                            json!({"state":"VERIFYING","assignments":[],"recheck":recheck_after_verification,
                            "verificationWait":true,"retryInSeconds":left.as_secs()}),
                        );
                    }
                    if recheck_after_verification {
                        return Ok(json!({"recheck":true}));
                    }
                    continue;
                }
                TaskState::AnswerReady | TaskState::Reconciling => {
                    if state == TaskState::Reconciling {
                        let t = task.clone();
                        if recv(self.executor.read(move |db| {
                            lifecycle::outcome_readiness::provider_in_flight(db, &t, None)
                        })?)
                        .await?
                        {
                            return Ok(json!({"state":state,"assignments":[],"obstacleWait":true}));
                        }
                    }
                    let checkout = self.execution_checkout(&task, &owner).await?;
                    let root = checkout.path().to_owned();
                    let (mut e, manifest) = native_effects::observe_manifest(root.clone()).await?;
                    let release_task = task.clone();
                    if let Some(policy) = recv(self.executor.read(move |db| {
                        lifecycle::project_release::policy_for(db, &release_task)
                    })?)
                    .await?
                    {
                        let valid =
                            crate::project_release_owner::validate_source_policy(&root, &policy)
                                .await
                                .is_ok()
                                && crate::project_release_owner::clean_snapshot(
                                    &root,
                                    &policy.reference,
                                )
                                .await
                                .is_ok_and(|(_, clean)| {
                                    clean.head == e.head && clean.project_digest == e.project_digest
                                });
                        if !valid {
                            e.head = None;
                        }
                    }
                    e.checkout_evidence = checkout.evidence(owner.epoch);
                    let ignored = e.ignored_digest.clone();
                    let t = task.clone();
                    let o = owner.clone();
                    let sprint_state = self.workspace_state.clone();
                    let sprint_routes = self.routes.read().unwrap().clone();
                    let (completed, release_wait)=recv(self.executor.publication(move|store|{
                        let publisher=Publisher::new(store);
                        // A reviewed sprint revision is applied or handed to the owner first.
                        if let Some(state) = &sprint_state {
                            let root = store.key().checkout_root().to_owned();
                            let _ = crate::machine::sprint_revision::settle(store, state, &t,
                                &|c| sprint_routes.as_ref()?.sprint_route(&root, c).ok().flatten());
                        }
                        let rows=store.read(|db|{
                            let mut q=db.prepare("SELECT json_set(n.result_json,'$.assignment_ref',n.assignment_ref) FROM runtime_nodes n JOIN runtime_tasks t USING(task_id) WHERE n.task_id=? AND n.revision=t.revision AND n.result_json IS NOT NULL ORDER BY n.rowid")?;
                            let rows=q.query_map([&t],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
                            Ok(rows)
                        })?;
                        let mut e=e;
                        for row in rows{
                            let v:Value=serde_json::from_str(&row)?;
                            let report=v["report_ref"].as_str().ok_or(CoreError::Refused("assignment_report_missing"))?;
                            e.artifacts.insert(report.into(),publisher.read_report(&t,report,None,4000)?.sha256);
                            let history=store.read(|db| {
                                let channel:Option<String>=db.query_row("SELECT c.channel_id FROM trusted_channels c JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.attempt_id=c.attempt_id WHERE c.task_id=? AND p.idempotency_key=? ORDER BY c.rowid DESC LIMIT 1",
                                    (&t,v["assignment_ref"].as_str()),|r|r.get(0)).optional()?;
                                match channel {Some(c)=>lifecycle::worker_checks::load_runs(db,&t,&c),None=>Ok(Vec::new())}
                            })?;
                            let mut checks=v["checks"].as_array().cloned().unwrap_or_default();
                            let relevant=lifecycle::worker_checks::relevant_references(&checks,&history);
                            checks.extend(history.into_iter().filter(|r|r.receipt["tool_call_ref"].as_str().is_some_and(|r|relevant.contains(r))).map(|r|r.receipt));
                            let mut seen=std::collections::BTreeSet::new();
                            for check in &checks {
                                if let Some(reference)=check["tool_call_ref"].as_str(){
                                    if !seen.insert(reference.to_owned()) {continue;}
                                    let output:Option<(String,String,String,i64)>=store.read(|db|Ok(db.query_row(
                                        "SELECT l.id,l.filename,l.source_ref,l.byte_count FROM runtime_requests r JOIN large_outputs l
                                        ON l.id=coalesce(json_extract(r.result_json,'$.large_output_id'),json_extract(r.result_json,'$.reply.structuredContent.large_output_id'))
                                        AND l.task_id=r.task_id AND l.owner_scope=r.actor WHERE r.task_id=? AND r.operation IN ('command_run','outside_command')
                                        AND coalesce(json_extract(r.result_json,'$.tool_call_ref'),json_extract(r.result_json,'$.reply.structuredContent.tool_call_ref'))=?",
                                        (&t,reference),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?))?;
                                    if let Some((id,file,expected,size))=output{
                                        if file.contains('/')||file.contains(".."){continue;}
                                        let Ok(mut file)=cortex_core::store::locks::open_private(&store.key().directory().join(&t).join(".native-output").join(file),false,false) else {continue};
                                        let Ok((hash,count))=crate::native_commands::fingerprint(&mut file) else {continue};
                                        // An unavailable unrelated run stays unknown; it must not
                                        // certify a link or masquerade as a successful later run.
                                        if hash==expected && count as i64==size { e.artifacts.insert(id,hash); }
                                    }
                                }
                            }
                        }
                        store.write(|db|{
                            ownership::check_tx(db,&t,&o)?;
                            let workers=db.prepare("SELECT attempt_id FROM delegation_provisioning WHERE task_id=? AND role_id!='orchestrator' AND status='terminated'")?
                                .query_map([&t],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
                            for a in workers{e.workers.insert(a,ProcessObservation::ConfirmedExited);}
                            // Completion compares what the approving review bound.
                            crate::native_change_set::bind_task_files_tx(db,&root,&t,&mut e)?;
                            // Owner messages recorded while this revision ran apply here, after its
                            // workers, review and verification: the coordinator replans with them
                            // instead of the result completing past them.
                            if lifecycle::steering::apply_pending_tx(db,&t)? {return Ok((false,false));}
                            if completion::refresh_sealed_verification_tx(db,&t,&e)? {return Ok((false,false));}
                            if lifecycle::sprint_impact::pending(db, &t)?.is_none()
                                && !require_producer_outputs_tx(store, db, &t, true)? {
                                return Ok((true,false));
                            }
                            let release_source = (!e.metadata_only && !e.cap_reached && !e.incomplete)
                                .then_some(e.project_digest.as_deref()).flatten();
                            if let Err(error) = lifecycle::release_qualification::require(db,&t,release_source)
                                .and_then(|()| lifecycle::project_release::require(db,&t,&e)) {
                                if error.code() == "release_qualification_required" {
                                    return Ok((false,true));
                                }
                                return Err(error);
                            }
                            let saved:Option<String>=db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id=?",[&t],|r|r.get(0))?;
                            if saved.is_none() {
                                // Only the clean fast path may compose without a coordinator.
                                if lifecycle::reconciliation::compose_runtime_synthesis_tx(db,&t,manifest.as_ref(),ignored.as_deref())?.is_none() {
                                    return Ok((false,false));
                                }
                            }
                            let certification = if state==TaskState::AnswerReady { lifecycle::reconciliation::close_answer_tx(db,&t,&e) }
                                else { completion::complete_tx(db,&t,&e) };
                            match certification {
                                Err(CoreError::Refused("outcome_provider_unconfirmed")) => {
                                    db.execute("UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?", [&t])?;
                                    return Ok((false,false));
                                }
                                Err(CoreError::Refused("sprint_plan_completion_required")) => {
                                    db.execute("UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?", [&t])?;
                                    return Ok((false,false));
                                }
                                Err(CoreError::Refused("completion_unresolved_prior_worker_check")) => {
                                    if !domain::return_to_coordinator_tx(db,&t,"unresolved_prior_worker_check")? {
                                        domain::stop_tx(db,&t,"unresolved_prior_worker_check")?;
                                    }
                                    return Ok((true,false)); // Return the new durable state, without publishing synthesis.
                                }
                                // Input still waiting for the coordinator holds completion:
                                // each blocking item is named once, and the coordinator's next
                                // turn (which carries it in its capsule) delivers it, instead
                                // of the driver stopping into the strategy ladder.
                                // An owner change of a sprint member waits for its impact
                                // verdict: named once, the coordinator's next turn records it.
                                Err(CoreError::Refused("sprint_impact_pending")) => {
                                    lifecycle::sprint_impact::record_pending_tx(db,&t)?;
                                    return Ok((false,false));
                                }
                                Err(CoreError::Refused("completion_pending_input")) => {
                                    let items=completion::pending_input_tx(db,&t)?;
                                    let last:Option<String>=db.query_row("SELECT json_extract(payload_json,'$.items') FROM runtime_events
                                        WHERE task_id=? AND type='COMPLETION_INPUT_PENDING' ORDER BY id DESC LIMIT 1",[&t],|r|r.get(0)).optional()?;
                                    if last.and_then(|s|serde_json::from_str::<Value>(&s).ok()).as_ref()!=Some(&json!(items)) {
                                        lifecycle::event_tx(db,&t,"COMPLETION_INPUT_PENDING",json!({"items":items}))?;
                                    }
                                    return Ok((false,false));
                                }
                                Err(CoreError::Refused("release_qualification_required")) => {
                                    return Ok((false,true));
                                }
                                result => result?,
                            }
                            if domain::task_tx(db, &t)?.0 == TaskState::Planning {
                                return Ok((true, false)); // Completion was invalidated by checkout drift.
                            }
                            let synthesis:String=db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id=?",[&t],|r|r.get(0))?;
                            let sessions=db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=?
                                AND json_extract(client_info,'$.name')='cortex-rust-acp'")?
                                .query_map([&t],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
                            for session in sessions {
                                let mut seq:i64=db.query_row("SELECT coalesce(max(seq),-1)+1 FROM (
                                    SELECT seq FROM host_transcript WHERE session_id=? UNION ALL
                                    SELECT seq FROM host_updates WHERE session_id=?)",(&session,&session),|r|r.get(0))?;
                                let chars:Vec<_>=synthesis.chars().collect();
                                let message_id=format!("synthesis:{session}:{seq}");
                                for part in chars.chunks(16_000) {
                                    let text:String=part.iter().collect();
                                    db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES (?,?,'agent_message',?,?,?)",
                                        (&session,seq,text,&message_id,cortex_core::now()))?;
                                    seq+=1;
                                }
                            }
                            Ok((true,false))
                        })
                    })?).await?;
                    if release_wait {
                        return Ok(json!({"state":state,"releaseQualificationWait":true}));
                    }
                    if completed {
                        let t = task.clone();
                        let state = recv(self.executor.write(move |db| domain::task_tx(db, &t))?)
                            .await?
                            .0;
                        return Ok(json!({"state":state}));
                    }
                    return Ok(json!({"state":"RECONCILING","coordinator":true}));
                }
                _ => return Ok(json!({"state":state})),
            }
        }
        Err(CoreError::Refused("native_driver_progress_limit"))
    }
}

pub(super) mod review_packet;
pub(super) mod verification;
mod verifier_base;
use verification::Verified;

#[cfg(test)]
mod sprint_tests;

#[cfg(test)]
mod restart_question_tests;

pub(crate) mod sprints;

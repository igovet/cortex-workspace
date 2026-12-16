//! Runtime-owned progress. Models can submit plans/results, never certification.
//! Embedding calls advance after a settled turn and process wait, or after reopen.
use crate::{native_effects, native_sessions::NativeHost};
use cortex_core::{
    lifecycle::{
        self,
        admission::{self, Admission},
        completion, domain,
        driver_step::{BoundaryDecision, CheckoutDecision, DriverStep, VerificationFact},
        execution::{self, require_producer_outputs_tx, ExecutionStep},
        review,
    },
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
        let objective = if let Some(source) =
            cortex_core::assignment_brief::paged_execution_objective(objective)
        {
            if let Some(guidance) = lifecycle::worker_checks::command_citation_guidance(objective) {
                item["command_citations"] = json!(guidance);
            }
            item["objective_source"] = source;
            item["objective"] = json!(cortex_core::assignment_brief::PAGED_OBJECTIVE_NOTE);
            cortex_core::assignment_brief::PAGED_OBJECTIVE_NOTE
        } else {
            objective
        };
        if let Some(answers) = lifecycle::waits::retired_writer_answers(db, task, revision, node)? {
            item["owner_question_continuation"] = answers;
        }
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

#[cfg(test)]
use lifecycle::worker_recovery::{self, RetryBatch};

#[cfg(test)]
fn retry_stopped_workers(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<RetryBatch> {
    worker_recovery::retry_stopped_workers_tx(db, task, crate::native_runtime::retry_window)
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
    expected_revision: i64,
) -> CoreResult<ExecutionPreparation> {
    if let Some(ready) = store.file_execution_ready(task, owner, expected_revision)? {
        return Ok(if ready {
            ExecutionPreparation::Ready
        } else {
            ExecutionPreparation::Inactive
        });
    }
    let current = store.read(|db| {
        ownership::check_tx(db, task, owner)?;
        Ok(
            domain::task_tx(db, task)? == (TaskState::Executing, expected_revision)
                && !lifecycle::automatic::held(db, task)?,
        )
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

#[cfg(test)]
fn claim_ready(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    scheduling: WorkspaceScheduling,
) -> CoreResult<Vec<String>> {
    scheduler::claim_ready_tx(db, task, owner, "native-host", &scheduling)
}

impl NativeHost {
    /// Observe the exact checkout before applying an authorized review continuation.
    pub async fn observe_review_recovery(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        task_file_assignment: Option<&str>,
    ) -> CoreResult<Option<lifecycle::completion::EvidenceSnapshot>> {
        let checkout = self.execution_checkout(task, owner).await?;
        let Ok(mut snapshot) = crate::native_effects::observe(checkout.path().to_owned()).await
        else {
            return Ok(None);
        };
        snapshot.checkout_evidence = checkout.evidence(owner.epoch);
        if let Some(assignment) = task_file_assignment {
            let task = task.to_owned();
            let assignment = assignment.to_owned();
            let paths = self
                .executor
                .read(move |db| lifecycle::completion::review_bound_files(db, &task, &assignment))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if let Some(paths) = paths {
                let root = checkout.path().to_owned();
                snapshot.task_files = tokio::task::spawn_blocking(move || {
                    crate::native_change_set::identify(&root, paths.into_iter().collect())
                })
                .await
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?;
            }
        }
        Ok(Some(snapshot))
    }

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
                    expected_revision,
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
                let revision = expected_revision;
                let claimed = execution::refill_tx(store, db, &t, &o, revision, &scheduling, crate::native_runtime::retry_window)?;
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
        self.advance_after_steering(task, owner, recheck_after_verification, 0)
            .await
            .map(super::native_step_view::into_value)
    }

    pub(super) async fn advance_after_steering(
        &self,
        task: String,
        owner: OwnerEpoch,
        recheck_after_verification: bool,
        failed_through: i64,
    ) -> CoreResult<DriverStep> {
        self.advance_scoped(
            task,
            owner,
            recheck_after_verification,
            failed_through,
            None,
        )
        .await
    }

    pub(super) async fn advance_accepted_plan(
        &self,
        task: String,
        owner: OwnerEpoch,
        revision: i64,
        failed_through: i64,
    ) -> CoreResult<DriverStep> {
        self.advance_scoped(task, owner, false, failed_through, Some(revision))
            .await
    }

    async fn advance_scoped(
        &self,
        task: String,
        owner: OwnerEpoch,
        recheck_after_verification: bool,
        failed_through: i64,
        accepted_revision: Option<i64>,
    ) -> CoreResult<DriverStep> {
        let mut driver = self.driver.lock().await;
        let mut manifest_revision = None;
        let review_worktrees = self.workspace_state.is_some();
        for _ in 0..8 {
            let t = task.clone();
            let o = owner.clone();
            let preparation = recv(self.executor.publication(move |store| {
                store.write(|db| {
                    if let Some(expected) = accepted_revision {
                        ownership::check_tx(db, &t, &o)?;
                        let (state, revision) = domain::task_tx(db, &t)?;
                        if revision != expected
                            || !matches!(state, TaskState::PlanReady | TaskState::Executing)
                        {
                            return Ok(admission::Preparation::Decided(DriverStep::Hold { state }));
                        }
                    }
                    admission::prepare_tx(store, db, &t, &o, review_worktrees)
                })
            })?)
            .await?;
            let (state, revision, defer_read_only, write_baseline) = match preparation {
                admission::Preparation::Decided(step) => return Ok(step),
                admission::Preparation::Inspect {
                    state,
                    revision,
                    defer_read_only,
                    write_baseline,
                } => (state, revision, defer_read_only, write_baseline),
            };
            let observe_execution = manifest_revision.take() == Some(revision);
            if matches!(state, TaskState::Planning | TaskState::Reconciling) {
                let t = task.clone();
                let o = owner.clone();
                let machine_state = self.workspace_state.clone();
                let settlement = recv(self.executor.publication(move |store| {
                    use cortex_core::workspace::worktrees::assignments;
                    let observe = |db: &rusqlite::Connection| -> CoreResult<_> {
                        ownership::check_tx(db, &t, &o)?;
                        Ok((
                            domain::task_tx(db, &t)?,
                            assignments::required_disposition(db, &t)?
                                || assignments::has_interrupted_integration(db, &t)?,
                        ))
                    };
                    let (observed, pending) = store.read(observe)?;
                    if !pending {
                        return Ok(DriverStep::after_coordinator_checkout(
                            (state, revision),
                            observed,
                            false,
                            pending,
                        ));
                    }
                    let result = crate::machine::settle_assignment_checkouts(
                        store,
                        machine_state.as_deref(),
                        &t,
                        &o,
                    );
                    let busy = match result {
                        Ok(()) => false,
                        Err(error)
                            if matches!(
                                error.code(),
                                "assignment_worktree_target_busy"
                                    | "assignment_worktree_not_settled"
                            ) =>
                        {
                            true
                        }
                        Err(error) => return Err(error),
                    };
                    let (observed, pending) = store.read(observe)?;
                    Ok(DriverStep::after_coordinator_checkout(
                        (state, revision),
                        observed,
                        busy,
                        pending,
                    ))
                })?)
                .await?;
                match settlement {
                    CheckoutDecision::Refresh => continue,
                    CheckoutDecision::Return(step) => return Ok(step),
                    CheckoutDecision::Proceed => {}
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
                            prepare_execution(store, machine_state.as_deref(), &t, &o, revision)
                        })?)
                        .await?;
                        if settled == ExecutionPreparation::Inactive {
                            continue;
                        }
                        // A resolver unblocks the checkout barrier itself. Publish its
                        // coordinator turn even when ordinary checkout work is still waiting.
                        let t = task.clone();
                        let o = owner.clone();
                        if let Some(step) = recv(self.executor.read(move |db| {
                            DriverStep::after_execution_checkout(db, &t, &o, revision)
                        })?)
                        .await?
                        {
                            return Ok(step);
                        }
                        checkout_wait = settled.waits();
                        checkout_busy = settled == ExecutionPreparation::CheckoutBusy;
                        if !checkout_wait && accepted_revision.is_none() {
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
                        let step = execution::advance_tx(store,db,&t,&o,&scheduling,crate::native_runtime::retry_window,
                            execution::Observation {state,revision,checkout_wait,checkout_busy,defer_read_only,write_baseline,
                                observe_execution,failed_through,e:&e,baseline_manifest:baseline_manifest.as_ref()})?;
                        let ExecutionStep::Claimed(context) = step else {return Ok(step)};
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
                        Ok(match admission::after_claim_tx(db, &t, context, assignments)? {
                            Admission::Step(step) => ExecutionStep::Return(step),
                            Admission::ExhaustionRouted => ExecutionStep::Continue,
                        })
                    }))?).await?;
                    if let ExecutionStep::ObserveExecutionManifest { revision } = step {
                        manifest_revision = Some(revision);
                        continue;
                    }
                    let ExecutionStep::Return(mut step) = step else {
                        continue;
                    };
                    if let DriverStep::Dispatch {
                        revision,
                        assignments: items,
                        ..
                    } = &mut step
                    {
                        let mut retry = false;
                        for item in items {
                            if item["stage"] != "review" {
                                continue;
                            }
                            let (Some(node), Some(assignment)) =
                                (item["node"].as_str(), item["assignment_ref"].as_str())
                            else {
                                return Err(CoreError::Refused("review_assignment_unavailable"));
                            };
                            if lifecycle::sprint_impact::is_revision_review(node) {
                                continue;
                            }
                            let Some(packet) = self
                                .prepare_review_packet(&task, &owner, *revision, node, assignment)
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
                    let lease = {
                        let mut running = self
                            .verification_running
                            .lock()
                            .map_err(|_| CoreError::Refused("verification_guard_unavailable"))?;
                        running.insert(task.clone()).then(|| VerificationLease {
                            running: &self.verification_running,
                            task: task.clone(),
                        })
                    };
                    let fact = if let Some(lease) = lease {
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
                        match verified? {
                            Verified::CheckoutBlocked => VerificationFact::CheckoutBlocked,
                            Verified::Waiting(left) => VerificationFact::Waiting(left),
                            Verified::Recorded => VerificationFact::Recorded,
                            Verified::Replanned => VerificationFact::Replanned,
                        }
                    } else {
                        VerificationFact::AlreadyRunning
                    };
                    if let Some(step) =
                        DriverStep::after_verification(fact, revision, recheck_after_verification)
                    {
                        return Ok(step);
                    }
                }
                _ => {
                    let t = task.clone();
                    let o = owner.clone();
                    match recv(self.executor.read(move |db| {
                        DriverStep::before_boundary(db, &t, &o, (state, revision))
                    })?)
                    .await?
                    {
                        BoundaryDecision::Return(step) => return Ok(step),
                        BoundaryDecision::ObserveCompletion => {}
                    }
                    let checkout = self.execution_checkout(&task, &owner).await?;
                    let root = checkout.path().to_owned();
                    let mut e = native_effects::observe(root.clone()).await?;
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
                    let t = task.clone();
                    let o = owner.clone();
                    let sprint_state = self.workspace_state.clone();
                    let sprint_routes = self.routes.read().unwrap().clone();
                    return recv(self.executor.publication(move|store|{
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
                            let (step,synthesis) = match execution::finish_tx(store,db,&t,&o,(state,revision),&e)? {
                                execution::Finish::Step(step) => return Ok(step),
                                execution::Finish::Publish{step,synthesis} => (step,synthesis),
                            };
                            let sessions=db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=?
                                AND json_extract(client_info,'$.name')='cortex-rust-acp'")?
                                .query_map([&t],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
                            for session in sessions {
                                let mut seq:i64=db.query_row("SELECT coalesce(max(seq),-1)+1 FROM (
                                    SELECT max(seq) AS seq FROM host_transcript WHERE session_id=? UNION ALL
                                    SELECT max(seq) FROM host_updates WHERE session_id=?)",(&session,&session),|r|r.get(0))?;
                                let chars:Vec<_>=synthesis.chars().collect();
                                let message_id=format!("synthesis:{session}:{seq}");
                                for part in chars.chunks(16_000) {
                                    let text:String=part.iter().collect();
                                    let body = cortex_core::store::journal::store_body(db, &session, seq, "text", &text)?;
                                    db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES (?,?,'agent_message',?,?,?)",
                                        (&session,seq,body,&message_id,cortex_core::now()))?;
                                    seq+=1;
                                }
                            }
                            Ok(step)
                        })
                    })?).await;
                }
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

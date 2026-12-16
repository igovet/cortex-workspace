//! Transactional scheduling and review settlement. The host observes files
//! before entry and renders the reserved batch in this same transaction.
use super::{
    admission::{self, ClaimContext},
    completion, domain,
    driver_step::{DriverStep, RecheckReason, WaitReason},
    review,
    worker_recovery::{self, RetryBatch},
};
use crate::{
    lifecycle,
    ownership::{self, OwnerEpoch},
    scheduler, CoreError, CoreResult, TaskState,
};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::{json, Value};
pub fn require_producer_outputs_tx(
    store: &crate::Store,
    db: &rusqlite::Transaction<'_>,
    task: &str,
    completing: bool,
) -> CoreResult<bool> {
    let Some(issue) = crate::deliverables::producer_issue(store, db, task, completing)? else {
        return Ok(true);
    };
    lifecycle::event_tx(db, task, "SPRINT_OUTPUT_REQUIRED", issue)?;
    const REASON: &str = "sprint_output_required";
    if !domain::return_to_coordinator_tx(db, task, REASON)? {
        domain::stop_tx(db, task, REASON)?;
    }
    Ok(false)
}

pub enum ExecutionStep {
    Continue,
    ObserveExecutionManifest { revision: i64 },
    Return(DriverStep),
    Claimed(ClaimContext),
}
pub struct Observation<'a> {
    pub state: TaskState,
    pub revision: i64,
    pub checkout_wait: bool,
    pub checkout_busy: bool,
    pub defer_read_only: bool,
    pub write_baseline: bool,
    pub observe_execution: bool,
    pub failed_through: i64,
    pub e: &'a completion::EvidenceSnapshot,
    pub baseline_manifest: Option<&'a std::collections::BTreeMap<String, String>>,
}

pub fn advance_tx(
    store: &crate::Store,
    db: &Transaction<'_>,
    t: &str,
    o: &OwnerEpoch,
    scheduling: &dyn scheduler::SchedulingPolicy,
    retry_window: fn() -> scheduler::retry::RetryWindow,
    observation: Observation<'_>,
) -> CoreResult<ExecutionStep> {
    let Observation {
        state,
        revision,
        checkout_wait,
        checkout_busy,
        defer_read_only,
        write_baseline,
        observe_execution,
        failed_through,
        e,
        baseline_manifest,
    } = observation;
    let review_worktrees = scheduling.supports_review_worktrees();
    ownership::check_tx(db, t, o)?;
    if domain::task_tx(db, t)? != (state, revision) {
        return Err(CoreError::Refused("native_state_changed"));
    }
    if let Some(step) = admission::peer_wait_tx(db, t, state, revision)? {
        return Ok(ExecutionStep::Return(step));
    }
    let wait =
        |revision, reason| ExecutionStep::Return(DriverStep::wait(state, revision, reason, None));
    crate::deliverables::continue_tx(store, db, t)?;
    let RetryBatch::Active {
        preserved_wait,
        restart_question,
    } = worker_recovery::retry_stopped_workers_tx(db, t, retry_window)?
    else {
        return Ok(ExecutionStep::Continue);
    };
    let active:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND kind=\'worker\' AND state!=\'released\')",[t],|r|r.get(0))?;
    use crate::workspace::worktrees::assignments as checkouts;
    let checkout_decision = state == TaskState::Executing
        && (checkouts::pending_disposition(db, t)? || checkouts::required_disposition(db, t)?);
    if !active && lifecycle::automatic::deferred_technical_stop(db, t)? {
        if !checkout_wait
            && !checkout_decision
            && lifecycle::automatic::resume_deferred_stop_tx(db, t)?
        {
            return Ok(ExecutionStep::Continue);
        }
        if !checkout_wait && !checkout_decision {
            return Ok(wait(Some(revision), WaitReason::Preserved));
        }
    }
    if !active
        && !restart_question
        && !checkout_wait
        && !checkout_decision
        && domain::resume_deferred_replan_tx(db, t)?
    {
        return Ok(ExecutionStep::Continue);
    }
    // Sample before admission. A retry expiring during
    // admission must still wake the driver if it was skipped.
    let claim_started = scheduler::policy::NativePolicy::default().now_seconds;
    let mut claimed = false;
    match state {
        TaskState::PlanReady => {
            // An owner message that arrived during the planning turn applies
            // before the plan starts: back to the coordinator with it.
            if lifecycle::steering::apply_pending_tx(db, t)? {
                return Ok(ExecutionStep::Continue);
            }
            if completion::resume_phase_tx(db, t, revision)? {
                return Ok(ExecutionStep::Continue);
            }
            let recovering = completion::begin_checkout_recovery_tx(db, t, e)?;
            if !recovering && defer_read_only {
                completion::defer_read_only_baseline_tx(db, t, e)?;
            } else if !recovering {
                completion::execution_baseline_tx(db, t, e)?;
            }
            if let (Some(digest), Some(manifest)) = (e.project_digest.as_deref(), baseline_manifest)
            {
                lifecycle::reconciliation::record_baseline_manifest_tx(db, t, digest, manifest)?;
            }
            // A replacement plan can retain every completed result. There is
            // no worker to claim in that case. Re-enter Executing so the
            // ordinary manifest, review and verification gates still run.
            if recovering
                || (revision > 1
                    && db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_nodes
                            WHERE task_id=?1 AND revision=?2 AND stage='execution')
                         AND NOT EXISTS(SELECT 1 FROM runtime_nodes
                            WHERE task_id=?1 AND revision=?2 AND status!='completed')",
                        (t, revision),
                        |row| row.get::<_, bool>(0),
                    )?)
            {
                return Ok(ExecutionStep::Continue);
            }
        }
        TaskState::Executing => {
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
                || checkouts::has_interrupted_integration(db, t)?;
            if let Some(conflict) =
                crate::workspace::worktrees::assignments::active_conflict(db, t)?
            {
                let id = conflict["conflict_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
                let node = lifecycle::shared_conflict::designated_node(db, t, id)?
                    .ok_or(CoreError::Refused("shared_conflict_assignment_missing"))?;
                let status: String = db.query_row(
                    "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                    (t, revision, &node),
                    |row| row.get(0),
                )?;
                if matches!(status.as_str(), "failed" | "cancelled") {
                    return Err(CoreError::Refused("shared_conflict_resolution_failed"));
                }
                if status == "completed" {
                    return Ok(wait(Some(revision), WaitReason::SharedConflictSettled));
                }
            }

            if write_baseline && completion::needs_write_baseline(db, t, revision)? {
                completion::record_write_baseline_tx(db, t, e)?;
            }
            // A failed live page stays owed at the ordinary boundary.
            let boundary = lifecycle::steering::ClaimBoundary::Full { failed_through };
            if !admission::prepare_claim_tx(db, t, boundary)? {
                return Ok(wait(Some(revision), WaitReason::Steering));
            }
            let failed = lifecycle::obstacles::unparked_failure(db, t)?;
            lifecycle::outcome_review::queue_tx(db, t)?;
            let unfinished:bool=db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id) WHERE n.task_id=? AND n.revision=t.revision AND n.status!='completed' AND (n.stage!='outcome_review' OR n.status IN ('pending','running')))",
             [t],|r|r.get(0))?;
            // Do not abandon an unresolved decision or its pending
            // question when a different node fails or is stopped.
            // The current graph remains claimable until the decision settles.
            let coordinator_stopped = domain::coordinator_stop_pending(db, t)?;
            let owner_stopped = !failed && !active && domain::owner_stopped_work_is_idle_tx(db, t)?;
            if coordinator_stopped && !active {
                if !handoff_settled(db, t)? {
                    return Ok(wait(None, WaitReason::Obstacle));
                }
                let reason = "worker_stopped_by_coordinator";
                if !domain::return_to_coordinator_tx(db, t, reason)? {
                    domain::stop_tx(db, t, reason)?;
                }
            } else if !restart_question
                && failed
                && lifecycle::obstacles::has_local_handoff_failure(db, t)?
            {
                lifecycle::obstacles::return_handoff_to_coordinator_tx(db, t)?;
            } else if !restart_question && !active && (failed || owner_stopped) && !failure_held {
                let parked = lifecycle::obstacles::parked(db, t)?;
                let refusal =
                    failed && lifecycle::obstacles::unparked_failures_are_worker_refusals(db, t)?;
                // A failed producer holds its dependents. Drain
                // independent work, including unprovisioned claims
                // and timed retries, before retiring this graph.
                let independent = failed
                    && (preserved_wait
                        || db.query_row(
                            "SELECT EXISTS(SELECT 1 FROM runtime_nodes
                    WHERE task_id=? AND revision=? AND status='running')",
                            (t, revision),
                            |r| r.get::<_, bool>(0),
                        )?
                        || {
                            claimed = true;
                            !scheduler::claim_ready_tx(db, t, o, "native-host", scheduling)?
                                .is_empty()
                        }
                        || scheduler::policy::ready_retry_deadline_tx(
                            db,
                            t,
                            revision,
                            "execution",
                            claim_started,
                        )?
                        .is_some()
                        || admission::write_blocker_tx(db, t)?.is_some()
                        || lifecycle::waits::external_job_watch::parked(db, t)?
                        || lifecycle::waits::dependency::decision_stalled(db, t)?);
                // A graph-wide return cancels pending dependents. Keep the
                // failed sibling's recovery evidence on this revision until
                // the owner decision or scheduled outage recheck settles.
                if !independent
                    && !parked.iter().any(|(_, class, _)| {
                        matches!(
                            class.as_str(),
                            lifecycle::obstacles::OWNER_DECISION
                                | lifecycle::obstacles::EXTERNAL_OUTAGE
                        )
                    })
                {
                    if !handoff_settled(db, t)? {
                        return Ok(wait(None, WaitReason::Obstacle));
                    }
                    let recovery = worker_recovery::coordinator_recovery(
                        db,
                        t,
                        revision,
                        "execution",
                    )?;
                    if let Some(failure) = recovery.filter(|_| !refusal) {
                        if !return_after_worker_ending_tx(db, t, &failure)? {
                            return Ok(wait(None, WaitReason::Obstacle));
                        }
                        return Ok(ExecutionStep::Continue);
                    }
                    if refusal {
                        match lifecycle::automatic::settle_unknown_effects_tx(db, t) {
                            Ok(_) => {}
                            Err(error) if error.code() == "native_command_outcome_pending" => {
                                return Ok(wait(None, WaitReason::Obstacle));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    // Restore the original worker-local stop only
                    // while its exact failed claim is still current.
                    let deferred: Option<String> = db
                        .query_row(
                            "SELECT json_extract(e.payload_json,'$.reason')
                     FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
                       AND n.revision=?2 AND n.status='failed'
                       AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
                     WHERE e.task_id=?1 AND e.type='WORKER_FAILED' AND e.actor='runtime'
                       AND json_extract(e.payload_json,'$.revision')=?2
                       AND json_extract(e.payload_json,'$.deferred_handoff')=1
                     ORDER BY e.id DESC LIMIT 1",
                            (t, revision),
                            |r| r.get(0),
                        )
                        .optional()?;
                    let reason = if refusal {
                        "worker_refusal"
                    } else if failed {
                        deferred.as_deref().unwrap_or("worker_failed")
                    } else {
                        "worker_stopped_by_owner"
                    };
                    if lifecycle::automatic::route_blocked(reason) || reason == "worker_retry_limit"
                    {
                        lifecycle::event_tx(
                            db,
                            t,
                            "NATIVE_DRIVER_STOPPED",
                            json!({"reason":reason}),
                        )?;
                        domain::stop_tx(db, t, reason)?;
                    } else if !domain::return_to_coordinator_tx(db, t, reason)? {
                        domain::stop_tx(db, t, reason)?;
                    }
                }
            } else if !unfinished && !active {
                if !settlement_pending {
                    if review::outside_plan_decision(db, t)?
                        .is_some_and(|d| d != review::OutsidePlanDecision::Settled)
                    {
                        return Ok(wait(None, WaitReason::Obstacle));
                    }
                    if scheduler::policy::review_writer_tx(db, t)?.is_some()
                        && (!review_worktrees
                            || !scheduler::policy::review_snapshot_candidate(db, t)?)
                    {
                        return Ok(wait(None, WaitReason::WriteConflict));
                    }
                    if !observe_execution {
                        return Ok(ExecutionStep::ObserveExecutionManifest { revision });
                    }
                    if !require_producer_outputs_tx(store, db, t, false)? {
                        return Ok(ExecutionStep::Continue);
                    }
                    lifecycle::plan::record_execution_inputs_tx(db, t, baseline_manifest)?;
                    completion::add_review_tx(db, t, e)?;
                }
            }
        }
        TaskState::Reviewing => {
            if scheduler::policy::review_writer_tx(db, t)?.is_some()
                && (!review_worktrees || !scheduler::policy::review_snapshot_candidate(db, t)?)
            {
                return Ok(wait(None, WaitReason::WriteConflict));
            }
            // A parallel review is one gate.  Do not let the
            // newest row hide a failed slice (or a pending
            // sibling); the group must settle as a whole.
            let review_status: String = db.query_row(
                "WITH latest AS (
            SELECT n.node_id,n.revision FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
            WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review'
            ORDER BY n.rowid DESC LIMIT 1
        ), group_id AS (
            SELECT json_extract(e.payload_json,'$.slice_group') AS id
            FROM runtime_events e, latest
            WHERE e.task_id=? AND e.type='REVIEW_RERUN'
              AND json_extract(e.payload_json,'$.revision')=latest.revision
              AND json_extract(e.payload_json,'$.rerun')=latest.node_id
            ORDER BY e.id DESC LIMIT 1
        ), members AS (
            SELECT n.status FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
            WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review'
              AND (n.node_id=(SELECT node_id FROM latest)
                OR (typeof((SELECT id FROM group_id))='text' AND EXISTS(
                  SELECT 1 FROM runtime_events e
                  WHERE e.task_id=n.task_id AND e.type='REVIEW_RERUN'
                    AND json_extract(e.payload_json,'$.revision')=n.revision
                    AND json_extract(e.payload_json,'$.rerun')=n.node_id
                    AND json_extract(e.payload_json,'$.slice_group')=(SELECT id FROM group_id)
                    AND e.id=(SELECT max(e2.id) FROM runtime_events e2
                      WHERE e2.task_id=e.task_id AND e2.type='REVIEW_RERUN'
                        AND json_extract(e2.payload_json,'$.revision')=n.revision
                        AND json_extract(e2.payload_json,'$.rerun')=n.node_id
                        AND json_extract(e2.payload_json,'$.slice_group')=(SELECT id FROM group_id))
                )))
        ) SELECT CASE
            WHEN EXISTS(SELECT 1 FROM members WHERE status IN ('pending','running')) THEN 'pending'
            WHEN EXISTS(SELECT 1 FROM members WHERE status='failed') THEN 'failed'
            WHEN EXISTS(SELECT 1 FROM members WHERE status='cancelled') THEN 'cancelled'
            WHEN EXISTS(SELECT 1 FROM members WHERE status='completed') THEN 'completed'
            ELSE 'missing' END",
                (t, t, t),
                |r| r.get(0),
            )?;
            if !active && !restart_question {
                if review_status == "completed" {
                    review::advance_tx(db, t)?;
                } else if review_status == "failed" {
                    if let Some(failure) =
                        worker_recovery::coordinator_recovery(db, t, revision, "review")?
                    {
                        if !return_after_worker_ending_tx(db, t, &failure)? {
                            return Ok(wait(None, WaitReason::Obstacle));
                        }
                    } else if lifecycle::obstacles::park_failed_review_tx(db, t)? {
                        if !lifecycle::obstacles::retry_unblocked_tx(db, t)?.is_empty() {
                            // A pending review reserves the checkout again. Observe its
                            // new manifest only after that reservation is committed.
                            return Ok(ExecutionStep::Continue);
                        }
                    } else {
                        domain::stop_tx(db, t, "review_blocked")?;
                    }
                }
                // An owner-stopped reviewer is not a dead end either.
                else if review_status == "cancelled"
                    && domain::owner_stop_unhandled_tx(db, t)?
                    && !domain::return_to_coordinator_tx(db, t, "worker_stopped_by_owner")?
                {
                    domain::stop_tx(db, t, "worker_stopped_by_owner")?;
                }
            }
        }
        _ => return Err(CoreError::Refused("native_state_changed")),
    }
    let (current, revision) = domain::task_tx(db, t)?;
    if !matches!(current, TaskState::Executing | TaskState::Reviewing) {
        return Ok(ExecutionStep::Continue);
    }
    // A repair re-enters execution with a new graph. Apply pending owner
    // input and observe the checkout before reserving any repair assignment.
    if state == TaskState::Reviewing && current == TaskState::Executing {
        return Ok(ExecutionStep::Continue);
    }
    if !claimed {
        scheduler::claim_ready_tx(db, t, o, "native-host", scheduling)?;
    }

    Ok(ExecutionStep::Claimed(ClaimContext {
        state: current,
        revision,
        claim_started,
        active,
        preserved_wait,
        checkout_wait,
        checkout_decision,
    }))
}

/// A released worker slot alone does not settle a provision or a command.
fn handoff_settled(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let settled = lifecycle::automatic::require_processes_gone(db, task)
        .and_then(|()| lifecycle::effects::require_commands_settled(db, task));
    match settled {
        Ok(()) => Ok(true),
        Err(CoreError::Refused(
            "lost_worker_termination_unconfirmed" | "native_command_outcome_pending",
        )) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The graph is idle. Record only effects whose process settlement is known
/// before giving the coordinator authority to decide any further work.
fn return_after_worker_ending_tx(
    db: &Transaction<'_>,
    task: &str,
    failure: &Value,
) -> CoreResult<bool> {
    if !handoff_settled(db, task)? {
        return Ok(false);
    }
    match lifecycle::automatic::settle_unknown_effects_tx(db, task) {
        Ok(_) => {}
        Err(error) if error.code() == "native_command_outcome_pending" => return Ok(false),
        Err(error) => return Err(error),
    }
    // Older stores retained the exact ending under a generic outer reason.
    let reason = match (failure["reason"].as_str(), failure["failure_class"].as_str()) {
        (Some("worker_attempt_lost"), Some(cause @ ("owner_paused" | "runtime_restart"))) => cause,
        (reason, _) => reason.unwrap_or("worker_attempt_lost"),
    };
    if matches!(reason, "owner_paused" | "runtime_restart")
        && lifecycle::automatic::offer_interrupted_review_tx(db, task, failure)?
    {
        return Ok(true);
    }
    if !domain::return_to_coordinator_for_tx(
        db, task, reason, None, json!({"worker_ending": failure}),
    )? {
        let (_, revision) = domain::task_tx(db, task)?;
        let key = lifecycle::loop_guard::key("stop", "", reason);
        let history = lifecycle::loop_guard::history(db, task, &key, false)?;
        lifecycle::automatic::delivery::stage_tx(
            db,
            task,
            &history,
            json!({
                "reason":reason,
                "tried":["Recorded failed worker attempts and retained independent results.",
                    "Reached the coordinator return limit for the current instructions."],
                "blocked":"The outstanding work needs a changed approach or delivery input.",
                "details":{"undelivered":lifecycle::stall::unfinished(db, task, revision, None)?}
            }),
        )?;
    }
    Ok(true)
}

/// Refill only the released slots. Existing running assignments belong to the
/// current pump and must never be returned again by this entry point.
pub fn refill_tx(
    store: &crate::Store,
    db: &Transaction<'_>,
    t: &str,
    o: &OwnerEpoch,
    expected_revision: i64,
    scheduling: &dyn scheduler::SchedulingPolicy,
    retry_window: fn() -> scheduler::retry::RetryWindow,
) -> CoreResult<Vec<String>> {
    ownership::check_tx(db, t, o)?;
    let (state, revision) = domain::task_tx(db, t)?;
    if state != TaskState::Executing
        || revision != expected_revision
        || lifecycle::automatic::held(db, t)?
    {
        return Ok(Vec::new());
    }
    if admission::peer_wait_tx(db, t, state, revision)?.is_some() {
        return Ok(Vec::new());
    }
    crate::deliverables::continue_tx(store, db, t)?;
    let RetryBatch::Active {
        restart_question, ..
    } = worker_recovery::retry_stopped_workers_tx(db, t, retry_window)?
    else {
        return Ok(Vec::new());
    };
    if !admission::prepare_claim_tx(db, t, lifecycle::steering::ClaimBoundary::Refill)? {
        return Ok(Vec::new());
    }
    let localized = lifecycle::obstacles::has_local_handoff_failure(db, t)?;
    if localized && !restart_question {
        lifecycle::obstacles::return_handoff_to_coordinator_tx(db, t)?;
    }
    // A failed producer holds its dependents. Native scheduling
    // still admits independent work during the current batch.
    lifecycle::outcome_review::queue_tx(db, t)?;
    let claimed = scheduler::claim_ready_tx(db, t, o, "native-host", scheduling)?;
    if !claimed.is_empty() {
        lifecycle::progress::spend_tx(db, t, lifecycle::progress::PROGRESS_BUDGET)?;
    }

    Ok(claimed)
}

pub enum Finish {
    Step(DriverStep),
    Publish { step: DriverStep, synthesis: String },
}

/// The host records any transcript in the same commit. Changed verification
/// inputs route to the current decision boundary before publication.
pub fn finish_tx(
    store: &crate::Store,
    db: &Transaction<'_>,
    t: &str,
    owner: &OwnerEpoch,
    expected: (TaskState, i64),
    e: &completion::EvidenceSnapshot,
) -> CoreResult<Finish> {
    ownership::check_tx(db, t, owner)?;
    let (state, revision) = domain::task_tx(db, t)?;
    if (state, revision) != expected
        || !matches!(state, TaskState::AnswerReady | TaskState::Reconciling)
    {
        return Err(CoreError::Refused("native_state_changed"));
    }
    // A coordinator channel is valid only in planning or reconciliation.
    // Preserve the submitted answer as history, but never publish the old
    // synthesis when another input still has to reach the coordinator.
    let resume_input = |reason: &str| -> CoreResult<()> {
        if state == TaskState::AnswerReady {
            lifecycle::event_tx(
                db,
                t,
                "ANSWER_NOT_CERTIFIED",
                json!({"revision":revision,"reason":reason}),
            )?;
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [t],
            )?;
            domain::state_tx(db, t, TaskState::Planning, None)?;
        }
        Ok(())
    };
    let decide = |coordinator| -> CoreResult<Finish> {
        let (next, rev) = domain::task_tx(db, t)?;
        Ok(Finish::Step(if next == TaskState::Verifying {
            DriverStep::Recheck {
                reason: RecheckReason::SealedVerificationChanged,
                revision,
            }
        } else {
            DriverStep::boundary(db, t, next, rev, coordinator)?
        }))
    };
    // Owner messages recorded while this revision ran apply here, after its
    // workers, review and verification: the coordinator replans with them
    // instead of the result completing past them.
    if lifecycle::steering::apply_pending_tx(db, t)? {
        return decide(true);
    }
    if completion::refresh_sealed_verification_tx(db, t, e)? {
        return decide(true);
    }
    if lifecycle::sprint_impact::pending(db, t)?.is_none()
        && !require_producer_outputs_tx(store, db, t, true)?
    {
        return decide(false);
    }
    let release_source = (!e.metadata_only && !e.cap_reached && !e.incomplete)
        .then_some(e.project_digest.as_deref())
        .flatten();
    if let Err(error) = lifecycle::release_qualification::require(db, t, release_source)
        .and_then(|()| lifecycle::project_release::require(db, t, e))
    {
        if error.code() == "release_qualification_required" {
            return Ok(Finish::Step(DriverStep::wait(
                state,
                None,
                WaitReason::ReleaseQualification,
                None,
            )));
        }
        return Err(error);
    }
    let saved: bool = db.query_row(
        "SELECT synthesis IS NOT NULL FROM runtime_tasks WHERE task_id=?",
        [t],
        |r| r.get(0),
    )?;
    if !saved {
        resume_input("missing_answer")?;
        return decide(true);
    }
    let certification = if state == TaskState::AnswerReady {
        lifecycle::reconciliation::close_answer_tx(db, t, e)
    } else {
        completion::complete_tx(db, t, e)
    };
    match certification {
        // Older versions could leave an unpublished runtime draft behind.
        // Preserve the history and request a coordinator result on this revision.
        Err(error)
            if matches!(
                error.code(),
                "coordinator_synthesis_required" | "outcome_provider_unconfirmed"
            ) =>
        {
            if matches!(error, CoreError::CompletionGap { .. }) {
                completion::record_driver_stop_tx(db, t, &error)?;
            }
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [t],
            )?;
            return decide(true);
        }
        Err(CoreError::Refused("sprint_plan_completion_required")) => {
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [t],
            )?;
            return decide(true);
        }
        Err(CoreError::Refused("completion_unresolved_prior_worker_check")) => {
            if !domain::return_to_coordinator_tx(db, t, "unresolved_prior_worker_check")? {
                domain::stop_tx(db, t, "unresolved_prior_worker_check")?;
            }
            return decide(false); // Return the new durable state, without publishing synthesis.
        }
        // Input still waiting for the coordinator holds completion:
        // each blocking item is named once, and the coordinator's next
        // turn (which carries it in its capsule) delivers it, instead
        // of the driver stopping into the strategy ladder.
        // An owner change of a sprint member waits for its impact
        // verdict: named once, the coordinator's next turn records it.
        Err(CoreError::Refused("sprint_impact_pending")) => {
            lifecycle::sprint_impact::record_pending_tx(db, t)?;
            resume_input("sprint_impact_pending")?;
            return decide(true);
        }
        Err(CoreError::Refused("completion_pending_input")) => {
            let items = completion::pending_input_tx(db, t)?;
            let last: Option<String> = db
                .query_row(
                    "SELECT json_extract(payload_json,'$.items') FROM runtime_events
            WHERE task_id=? AND type='COMPLETION_INPUT_PENDING' ORDER BY id DESC LIMIT 1",
                    [t],
                    |r| r.get(0),
                )
                .optional()?;
            if last
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .as_ref()
                != Some(&json!(items))
            {
                lifecycle::event_tx(db, t, "COMPLETION_INPUT_PENDING", json!({"items":items}))?;
            }
            resume_input("completion_pending_input")?;
            return decide(true);
        }
        Err(CoreError::Refused("release_qualification_required")) => {
            return Ok(Finish::Step(DriverStep::wait(
                state,
                None,
                WaitReason::ReleaseQualification,
                None,
            )));
        }
        result => result?,
    }
    if domain::task_tx(db, t)?.0 == TaskState::Planning {
        return decide(false); // Completion was invalidated by checkout drift.
    }
    let synthesis: String = db.query_row(
        "SELECT synthesis FROM runtime_tasks WHERE task_id=?",
        [t],
        |r| r.get(0),
    )?;

    let (next, rev) = domain::task_tx(db, t)?;
    Ok(Finish::Publish {
        step: DriverStep::boundary(db, t, next, rev, false)?,
        synthesis,
    })
}

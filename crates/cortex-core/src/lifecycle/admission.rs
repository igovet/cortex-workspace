//! Decisions made in the same transaction as the scheduler's claims.
use super::{
    driver_step::{DriverStep, WaitReason},
    obstacles, steering, waits,
};
use crate::{scheduler, CoreResult, TaskState};
use rusqlite::Transaction;
use serde_json::Value;

/// Reconcile a peer dependency at both observation and commit. A release
/// between those points cannot grant a stale claim.
pub fn peer_wait_tx(
    db: &Transaction<'_>,
    task: &str,
    state: TaskState,
    revision: i64,
) -> CoreResult<Option<DriverStep>> {
    use scheduler::policy::{peer_task_wait, peer_yield};
    peer_yield::reconcile_tx(db, task)?;
    peer_task_wait::reconcile_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(None);
    }
    let reason = if peer_task_wait::held(db, task)? {
        WaitReason::PeerTask
    } else if peer_yield::held(db, task)? {
        WaitReason::PeerYield
    } else {
        return Ok(None);
    };
    Ok(Some(DriverStep::wait(state, Some(revision), reason, None)))
}

/// External observations are requested only after this transaction commits.
pub enum Preparation {
    Decided(DriverStep),
    Inspect {
        state: TaskState,
        revision: i64,
        defer_read_only: bool,
        write_baseline: bool,
    },
}

pub fn prepare_tx(
    store: &crate::Store,
    db: &Transaction<'_>,
    task: &str,
    owner: &crate::ownership::OwnerEpoch,
    review_worktrees: bool,
) -> CoreResult<Preparation> {
    use super::{automatic, completion, domain, reconciliation};
    use scheduler::policy;
    crate::ownership::check_tx(db, task, owner)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if let Some(wait) = peer_wait_tx(db, task, state, revision)? {
        return Ok(Preparation::Decided(wait));
    }
    if matches!(
        state,
        TaskState::PlanReady
            | TaskState::Executing
            | TaskState::Reviewing
            | TaskState::Verifying
            | TaskState::Reconciling
            | TaskState::AnswerReady
    ) {
        crate::deliverables::continue_tx(store, db, task)?;
    }
    if automatic::held(db, task)? {
        return Ok(Preparation::Decided(DriverStep::Hold { state }));
    }
    let needs_writer_release = match state {
        TaskState::Reviewing | TaskState::Verifying => {
            policy::review_writer_tx(db, task)?.is_some()
                && (state == TaskState::Verifying
                    || !review_worktrees
                    || !policy::review_snapshot_candidate(db, task)?)
        }
        TaskState::Reconciling | TaskState::AnswerReady => {
            policy::verification_reacquires_checkout(db, task)?
                && policy::review_writer_tx(db, task)?.is_some()
        }
        _ => false,
    };
    if needs_writer_release {
        return Ok(Preparation::Decided(DriverStep::wait(
            state,
            None,
            WaitReason::WriteConflict,
            None,
        )));
    }
    Ok(Preparation::Inspect {
        state,
        revision,
        defer_read_only: state == TaskState::PlanReady
            && reconciliation::investigation_only(db, task)?
            && !crate::workspace::worktrees::assignments::needs_execution_recovery(
                db, task, revision,
            )?,
        write_baseline: state == TaskState::Executing
            && completion::needs_write_baseline(db, task, revision)?,
    })
}

/// Publish localized failures even if owner input defers admission. Both the
/// full pass and refill retry unblocked nodes only after the steering check.
pub fn prepare_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    boundary: steering::ClaimBoundary,
) -> CoreResult<bool> {
    obstacles::classify_failed_tx(db, task)?;
    if steering::defer_claim(db, task, boundary)? {
        return Ok(false);
    }
    obstacles::retry_unblocked_tx(db, task)?;
    Ok(true)
}

pub struct ClaimContext {
    pub state: TaskState,
    pub revision: i64,
    /// Sampled before the first claim so a retry expiring during admission
    /// still wakes the driver if the scheduler skipped it.
    pub claim_started: f64,
    pub active: bool,
    pub preserved_wait: bool,
    pub checkout_wait: bool,
    pub checkout_decision: bool,
}

pub enum Admission {
    Step(DriverStep),
    /// Delivery was staged in this transaction. Read the resulting state
    /// before returning a step to the runtime.
    ExhaustionRouted,
}

/// A previous access request can reserve the next place in the queue even
/// when no writer holds the requested path. Classify it in the claim
/// transaction and use the same lookup when refreshing the wait notice.
pub fn write_blocker_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<Option<Value>> {
    use scheduler::policy;
    if let Some(conflict) = policy::write_conflict(db, task)? {
        return Ok(Some(conflict));
    }
    let now = policy::NativePolicy::default().now_seconds;
    Ok(policy::claim_obstacles_tx(db, task, now)?
        .into_iter()
        .find(|item| {
            item["reason"] == "access_wait"
                && item["holder_task"].as_str().is_some_and(|id| id != task)
        })
        .map(|item| {
            serde_json::json!({
                "node": item["node"],
                "holder_task": item["holder_task"],
                "holder_assignment": item["holder_assignment"],
                "paths": item["scope"],
                "access_request": true,
            })
        }))
}

/// Inspect each parked reason only if a higher-priority reason has not won.
fn empty_batch_wait(
    context: &ClaimContext,
    obstacle: impl FnOnce() -> CoreResult<bool>,
    job_watch: impl FnOnce() -> CoreResult<bool>,
    dependency: impl FnOnce() -> CoreResult<bool>,
) -> CoreResult<Option<WaitReason>> {
    let reason = if !context.active && obstacle()? {
        WaitReason::Obstacle
    } else if job_watch()? {
        WaitReason::JobWatch
    } else if dependency()? {
        WaitReason::DependencyDecision
    } else if context.preserved_wait {
        WaitReason::Preserved
    } else if context.checkout_wait || context.checkout_decision {
        WaitReason::Checkout {
            decision: !context.checkout_wait,
        }
    } else {
        return Ok(None);
    };
    Ok(Some(reason))
}

/// Independent assignments take precedence over every parked branch. For
/// an empty batch retain the earliest retry even when another wait wins.
pub fn after_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    context: ClaimContext,
    assignments: Vec<Value>,
) -> CoreResult<Admission> {
    let ClaimContext {
        state,
        revision,
        claim_started,
        active,
        ..
    } = context;
    if !assignments.is_empty() {
        return Ok(Admission::Step(DriverStep::admission(
            task,
            state,
            revision,
            assignments,
            false,
            None,
        )));
    }
    let stage = if state == TaskState::Executing {
        "execution"
    } else {
        "review"
    };
    let retry_at =
        scheduler::policy::ready_retry_deadline_tx(db, task, revision, stage, claim_started)?;
    if let Some(reason) = empty_batch_wait(
        &context,
        || Ok(!obstacles::parked(db, task)?.is_empty()),
        || waits::external_job_watch::parked(db, task),
        || waits::dependency::decision_stalled(db, task),
    )? {
        return Ok(Admission::Step(DriverStep::wait(
            state,
            Some(revision),
            reason,
            retry_at,
        )));
    }
    let conflict = write_blocker_tx(db, task)?.is_some();
    if !active && !conflict && retry_at.is_none() && scheduler::retry::route_exhausted_tx(db, task)?
    {
        return Ok(Admission::ExhaustionRouted);
    }
    Ok(Admission::Step(DriverStep::admission(
        task,
        state,
        revision,
        assignments,
        conflict,
        retry_at,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn empty_batch_wait_priorities_and_fact_reads_cover_every_combination() {
        for mask in 0_u8..128 {
            let bit = |index: u8| mask & (1 << index) != 0;
            let context = ClaimContext {
                state: TaskState::Executing,
                revision: 1,
                claim_started: 0.0,
                active: bit(0),
                preserved_wait: bit(4),
                checkout_wait: bit(5),
                checkout_decision: bit(6),
            };
            let priority = [
                (bit(1) && !bit(0), WaitReason::Obstacle),
                (bit(2), WaitReason::JobWatch),
                (bit(3), WaitReason::DependencyDecision),
                (bit(4), WaitReason::Preserved),
                (bit(5), WaitReason::Checkout { decision: false }),
                (bit(6), WaitReason::Checkout { decision: true }),
            ];
            let winner = priority.iter().position(|(present, _)| *present);
            let facts = RefCell::new(Vec::new());
            let read = |index| {
                facts.borrow_mut().push(index);
                Ok(bit(index))
            };
            let actual = empty_batch_wait(&context, || read(1), || read(2), || read(3)).unwrap();
            assert_eq!(actual, winner.map(|index| priority[index].1), "{mask:07b}");
            let first_read = if bit(0) { 2 } else { 1 };
            let last_read = winner.map_or(3, |index| (index as u8 + 1).min(3));
            let expected_reads = (first_read..=last_read).collect::<Vec<_>>();
            assert_eq!(facts.into_inner(), expected_reads, "{mask:07b}");
        }
    }
}

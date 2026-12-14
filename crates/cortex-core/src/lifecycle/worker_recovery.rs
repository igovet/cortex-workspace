//! Reconcile stopped workers before a full scheduling pass or a refill.
//! The caller owns the transaction and checks steering before claiming work.

use super::{
    automatic, domain,
    transition::worker_retry::{RetrySnapshot, WorkerCommand},
    waits,
};
use crate::{
    ports::ProcessObservation,
    scheduler::{
        policy,
        retry::{self, RetryObservation, RetryWindow},
    },
    CoreError, CoreResult, TaskState,
};
use rusqlite::Transaction;

#[derive(Debug, PartialEq, Eq)]
pub enum RetryBatch {
    Active {
        preserved_wait: bool,
        restart_question: bool,
    },
    Paused,
}

/// Read the host's retry window only for an attempt eligible for recovery.
/// Return an error to roll back the batch if a receipt is unresolved.
pub fn retry_stopped_workers_tx(
    db: &Transaction<'_>,
    task: &str,
    retry_window: fn() -> RetryWindow,
) -> CoreResult<RetryBatch> {
    waits::dependency::park_settled(db, task, None)?;
    waits::external_job_watch::park_settled(db, task, None)?;
    waits::cancel_lost_tx(db, task)?;
    let now = crate::now();
    let mut preserved_wait = false;
    let mut restart_question = false;
    let mut snapshot = RetrySnapshot::default();
    for mut wait in waits::projection_tx(db, task)? {
        if let (Some(assignment), Some(attempt)) =
            (wait["assignment_ref"].as_str(), wait["attempt_id"].as_str())
        {
            let decision = waits::restart_question_decision(db, &wait)?;
            if snapshot.observe(assignment, attempt, decision) {
                continue;
            }
        }
        if wait["status"] == "open" && wait["continuation_required"] == true {
            // The prior worker session is gone. Reuse the normal access policy
            // and backoff so a saved reservation can reach ready.
            policy::poll_access_tx(db, &mut wait, &now)?;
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
        match retry::retry_lost_tx(
            db,
            task,
            &RetryObservation {
                assignment: &assignment,
                attempt: Some(&attempt),
                process: ProcessObservation::ConfirmedExited,
                now,
                window: retry_window(),
            },
        ) {
            // This refusal precedes any retry mutation; other stopped siblings
            // can still continue in the same transaction.
            Err(error) if error.code() == "worker_wait_not_ready" => preserved_wait = true,
            Err(error)
                if error.code() == "worker_retry_limit"
                    || automatic::route_blocked(error.code()) =>
            {
                if !retry::fail_parallel_claim_tx(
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

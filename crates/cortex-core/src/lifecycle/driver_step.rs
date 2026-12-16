//! Decisions returned to the native driver. These types are deliberately not
//! deserializable. RuntimeAction is an input and cannot stand in for a decision.
use super::{automatic, domain, event_tx, steering};
use crate::{
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitReason {
    Steering,
    ReleaseQualification,
    JobWatch,
    DependencyDecision,
    Preserved,
    Verification,
    VerificationEnvironment { remaining: Duration, recheck: bool },
    PeerYield,
    PeerTask,
    Checkout { decision: bool },
    SharedConflictSettled,
    Obstacle,
    Retry,
    WriteConflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitScope {
    Task,
    Revision(i64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NextActor {
    Coordinator,
    Checkout,
    ObstacleHandler,
    DependencyHandler,
    WriteHolder,
    JobProbe,
    Verifier,
    Peer,
    Scheduler,
    ReleaseQualification,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeSignal {
    Task,
    TaskOrCapacity,
    TaskCapacityOrDependency,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Wake {
    pub scope: WaitScope,
    pub next: NextActor,
    pub signal: WakeSignal,
}

impl WaitReason {
    pub fn wake(self, revision: Option<i64>) -> Wake {
        use WakeSignal::*;
        let (next, signal) = match self {
            Self::Steering => (NextActor::Coordinator, Task),
            Self::JobWatch => (NextActor::JobProbe, Task),
            Self::ReleaseQualification => (NextActor::ReleaseQualification, Task),
            Self::Verification | Self::VerificationEnvironment { .. } => {
                (NextActor::Verifier, Task)
            }
            Self::PeerYield | Self::PeerTask => (NextActor::Peer, Task),
            Self::Preserved => (NextActor::Scheduler, Task),
            Self::Retry => (NextActor::Scheduler, TaskOrCapacity),
            Self::Checkout { .. } => (NextActor::Checkout, TaskOrCapacity),
            Self::Obstacle | Self::SharedConflictSettled => {
                (NextActor::ObstacleHandler, TaskOrCapacity)
            }
            Self::DependencyDecision => (NextActor::DependencyHandler, TaskCapacityOrDependency),
            Self::WriteConflict => (NextActor::WriteHolder, TaskOrCapacity),
        };
        Wake {
            scope: revision.map_or(WaitScope::Task, WaitScope::Revision),
            next,
            signal,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecheckReason {
    BoundaryChanged,
    ExecutionCheckoutChanged,
    VerificationRecorded,
    VerificationReplanned,
    SealedVerificationChanged,
}

#[derive(Debug)]
pub enum Observation {
    WriteBlocker {
        task: String,
        state: TaskState,
        revision: i64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recipient {
    Coordinator,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    Planning,
    Recovery,
    Reconciliation,
}

#[derive(Debug)]
pub struct BoundaryEvent {
    pub id: i64,
    pub kind: String,
}

#[derive(Debug)]
pub enum StopReason {
    Terminal,
    Paused,
    WaitingForOwner,
    NoContinuation,
}

/// A coordinator checkout can change phase while settlement is running.
/// Refresh restarts the bounded pass without starting a coordinator turn.
#[derive(Debug)]
pub enum CheckoutDecision {
    Proceed,
    Refresh,
    Return(DriverStep),
}

#[derive(Debug)]
pub enum BoundaryDecision {
    ObserveCompletion,
    Return(DriverStep),
}

pub enum VerificationFact {
    AlreadyRunning,
    CheckoutBlocked,
    Waiting(Duration),
    Recorded,
    Replanned,
}

#[derive(Debug)]
pub enum DriverStep {
    Dispatch {
        state: TaskState,
        revision: i64,
        assignments: Vec<Value>,
    },
    Wait {
        state: TaskState,
        revision: Option<i64>,
        reason: WaitReason,
        wake: Wake,
        /// Earliest independent retry, even when another node has a longer wait.
        retry_at: Option<f64>,
    },
    Observe(Observation),
    SharedConflict {
        state: TaskState,
        revision: i64,
        conflict: Value,
    },
    /// State changed during observation or verification committed. Consume
    /// queued input and read the current revision before deciding again.
    Recheck {
        reason: RecheckReason,
        revision: i64,
    },
    Continue {
        state: TaskState,
        revision: i64,
        recipient: Recipient,
        purpose: Purpose,
        input: Option<BoundaryEvent>,
        coordinator: bool,
    },
    Hold {
        state: TaskState,
    },
    Stop {
        state: TaskState,
        reason: StopReason,
        blocker: Option<String>,
    },
}

impl DriverStep {
    pub fn after_coordinator_checkout(
        expected: (TaskState, i64),
        observed: (TaskState, i64),
        busy: bool,
        pending: bool,
    ) -> CheckoutDecision {
        if observed != expected {
            return CheckoutDecision::Refresh;
        }
        if busy || pending {
            return CheckoutDecision::Return(Self::wait(
                expected.0,
                Some(expected.1),
                WaitReason::Checkout { decision: false },
                None,
            ));
        }
        CheckoutDecision::Proceed
    }

    /// Only a recorded outcome or replan can pass the verification boundary.
    /// A caller that consumes queued input there must return to the pump.
    pub fn after_verification(
        fact: VerificationFact,
        revision: i64,
        recheck: bool,
    ) -> Option<Self> {
        let reason = match fact {
            VerificationFact::AlreadyRunning => WaitReason::Verification,
            VerificationFact::CheckoutBlocked => WaitReason::WriteConflict,
            VerificationFact::Waiting(remaining) => {
                WaitReason::VerificationEnvironment { remaining, recheck }
            }
            VerificationFact::Recorded => {
                return recheck.then_some(Self::Recheck {
                    reason: RecheckReason::VerificationRecorded,
                    revision,
                });
            }
            VerificationFact::Replanned => {
                return recheck.then_some(Self::Recheck {
                    reason: RecheckReason::VerificationReplanned,
                    revision,
                });
            }
        };
        Some(Self::wait(TaskState::Verifying, None, reason, None))
    }

    /// Settlement can outlive the revision that requested it. Read the
    /// conflict and its authority in one snapshot before opening a resolver.
    pub fn after_execution_checkout(
        db: &rusqlite::Connection,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Option<Self>> {
        ownership::check_tx(db, task, owner)?;
        let state = TaskState::Executing;
        if domain::task_tx(db, task)? != (state, revision) {
            return Ok(Some(Self::Recheck {
                reason: RecheckReason::ExecutionCheckoutChanged,
                revision,
            }));
        }
        if automatic::held(db, task)? {
            return Ok(Some(Self::Hold { state }));
        }
        Ok(
            super::shared_conflict::pending(db, task)?.map(|conflict| Self::SharedConflict {
                state,
                revision,
                conflict,
            }),
        )
    }

    /// Revalidate the snapshot before observing completion evidence or
    /// returning a coordinator/stop decision. A provider can still commit
    /// evidence while reconciliation is running.
    pub fn before_boundary(
        db: &Connection,
        task: &str,
        owner: &OwnerEpoch,
        expected: (TaskState, i64),
    ) -> CoreResult<BoundaryDecision> {
        ownership::check_tx(db, task, owner)?;
        let (state, revision) = expected;
        if domain::task_tx(db, task)? != expected {
            return Ok(BoundaryDecision::Return(Self::Recheck {
                reason: RecheckReason::BoundaryChanged,
                revision,
            }));
        }
        match state {
            TaskState::Reconciling
                if super::outcome_readiness::provider_in_flight(db, task, None)? =>
            {
                Ok(BoundaryDecision::Return(Self::wait(
                    state,
                    None,
                    WaitReason::Obstacle,
                    None,
                )))
            }
            TaskState::AnswerReady | TaskState::Reconciling => {
                Ok(BoundaryDecision::ObserveCompletion)
            }
            _ => Self::boundary(db, task, state, revision, false).map(BoundaryDecision::Return),
        }
    }

    pub fn boundary(
        db: &Connection,
        task: &str,
        state: TaskState,
        revision: i64,
        coordinator: bool,
    ) -> CoreResult<Self> {
        let purpose = match state {
            TaskState::Planning => Purpose::Planning,
            TaskState::Recovering => Purpose::Recovery,
            TaskState::Reconciling => Purpose::Reconciliation,
            _ => {
                let reason = match state {
                    TaskState::WaitingUser => StopReason::WaitingForOwner,
                    TaskState::Paused => StopReason::Paused,
                    state if state.terminal() => StopReason::Terminal,
                    _ => StopReason::NoContinuation,
                };
                let blocker = db.query_row(
                    "SELECT blocker FROM runtime_tasks WHERE task_id=?",
                    [task],
                    |r| r.get(0),
                )?;
                return Ok(Self::Stop {
                    state,
                    reason,
                    blocker,
                });
            }
        };
        // Name the actual event that precedes the continuation. Delivery is
        // tracked independently by steering, including input arriving later.
        let input = db
            .query_row(
                "SELECT id,type FROM runtime_events WHERE task_id=?
             AND type IN ('TASK_STATE_CHANGED','STEERING_APPLIED','USER_STEERING',
                'USER_ANSWER_RECEIVED','RETURNED_TO_COORDINATOR','ANSWER_NOT_CERTIFIED',
                'COMPLETION_INPUT_PENDING','VERIFICATION_PASSED','VERIFICATION_FAILED',
                'WORKER_FAILED','REVIEW_CHANGES_REQUESTED','PLAN_ACCEPTED','PLAN_AMENDED',
                'TECHNICAL_STOP_RECHECKED','AUTOMATIC_RESUMED')
             ORDER BY id DESC LIMIT 1",
                [task],
                |row| {
                    Ok(BoundaryEvent {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(Self::Continue {
            state,
            revision,
            recipient: Recipient::Coordinator,
            purpose,
            input,
            coordinator,
        })
    }

    pub fn wait(
        state: TaskState,
        revision: Option<i64>,
        reason: WaitReason,
        retry_at: Option<f64>,
    ) -> Self {
        Self::Wait {
            state,
            revision,
            reason,
            wake: reason.wake(revision),
            retry_at,
        }
    }

    /// The caller has already performed the only reservation pass. Never
    /// replace a non-empty batch with a wait on one of its siblings.
    pub fn admission(
        task: &str,
        state: TaskState,
        revision: i64,
        assignments: Vec<Value>,
        conflict: bool,
        retry_at: Option<f64>,
    ) -> Self {
        if !assignments.is_empty() {
            return Self::Dispatch {
                state,
                revision,
                assignments,
            };
        }
        let reason = match (conflict, retry_at) {
            (true, _) => WaitReason::WriteConflict,
            (false, Some(_)) => WaitReason::Retry,
            (false, None) => {
                return Self::Observe(Observation::WriteBlocker {
                    task: task.to_owned(),
                    state,
                    revision,
                })
            }
        };
        Self::wait(state, Some(revision), reason, retry_at)
    }
}

/// A coordinator route is observed outside the transaction. Revalidate the
/// phase before recording delivery, including a pause racing route lookup.
pub enum Continuation {
    Recheck {
        state: TaskState,
        revision: i64,
    },
    Stop,
    Prompt {
        state: TaskState,
        initial: automatic::InitialPlanning,
    },
}

pub fn prepare_continuation_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    expected: (TaskState, i64),
    input: Option<&BoundaryEvent>,
) -> CoreResult<Continuation> {
    ownership::check_tx(db, task, owner)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if state.terminal() || state == TaskState::Paused || automatic::held(db, task)? {
        return Ok(Continuation::Stop);
    }
    if (state, revision) != expected {
        return Ok(Continuation::Recheck { state, revision });
    }
    if let Some(input) = input {
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id=? AND type=?)",
            (task, input.id, &input.kind),
            |r| r.get(0),
        )?;
        if !bound {
            return Err(CoreError::Refused("native_state_changed"));
        }
    }
    match state {
        TaskState::Recovering => domain::settle_recovery_tx(db, task, TaskState::Planning)?,
        TaskState::Planning | TaskState::Reconciling => (),
        _ => return Err(CoreError::Refused("native_continuation_unavailable")),
    }
    let initial = automatic::initial_planning_tx(db, task)?;
    if initial == automatic::InitialPlanning::WaitingForOwner
        || automatic::consultation_dead_end_tx(db, task)?
    {
        return Ok(Continuation::Stop);
    }
    if automatic::coordinator_continuations(db, task)? >= automatic::COORDINATOR_NO_PROGRESS_LIMIT {
        // Commit the stop with the same view that observed the limit. A result
        // settling between two transactions must not inherit a stale stop.
        super::completion::record_driver_stop_tx(
            db,
            task,
            &CoreError::Refused(automatic::COORDINATOR_NO_PROGRESS),
        )?;
        automatic::stop_tx(db, task, automatic::COORDINATOR_NO_PROGRESS)?;
        return Ok(Continuation::Stop);
    }
    steering::apply_pending_tx(db, task)?;
    let state = domain::task_tx(db, task)?.0;
    let mut payload = json!({"state":state});
    if let Some(input) = input {
        payload["input_event"] = json!(input.id);
        payload["input_type"] = json!(input.kind);
    }
    event_tx(db, task, "NATIVE_COORDINATOR_CONTINUED", payload)?;
    Ok(Continuation::Prompt { state, initial })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_refresh_precedes_wait_and_verification_busy_always_waits() {
        for state in [TaskState::Planning, TaskState::Reconciling] {
            let expected = (state, 3);
            for changed in [(state, 4), (TaskState::Paused, 3)] {
                assert!(matches!(
                    DriverStep::after_coordinator_checkout(expected, changed, true, true),
                    CheckoutDecision::Refresh
                ));
            }
            for (busy, pending) in [(true, false), (false, true)] {
                assert!(matches!(
                    DriverStep::after_coordinator_checkout(expected, expected, busy, pending),
                    CheckoutDecision::Return(DriverStep::Wait {
                        reason: WaitReason::Checkout { decision: false },
                        revision: Some(3),
                        ..
                    })
                ));
            }
            assert!(matches!(
                DriverStep::after_coordinator_checkout(expected, expected, false, false),
                CheckoutDecision::Proceed
            ));
        }
        for recheck in [false, true] {
            assert!(matches!(
                DriverStep::after_verification(VerificationFact::AlreadyRunning, 3, recheck),
                Some(DriverStep::Wait {
                    reason: WaitReason::Verification,
                    ..
                })
            ));
        }
    }

    #[test]
    fn wait_scope_and_stop_reason_are_explicit() -> CoreResult<()> {
        assert_eq!(
            WaitReason::DependencyDecision.wake(Some(4)),
            Wake {
                scope: WaitScope::Revision(4),
                next: NextActor::DependencyHandler,
                signal: WakeSignal::TaskCapacityOrDependency,
            }
        );
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE runtime_tasks(task_id,blocker);
             INSERT INTO runtime_tasks VALUES ('t','answer_delivered');",
        )?;
        assert!(matches!(
            DriverStep::boundary(&db, "t", TaskState::WaitingUser, 4, false)?,
            DriverStep::Stop {
                reason: StopReason::WaitingForOwner,
                blocker: Some(code),
                ..
            } if code == "answer_delivered"
        ));
        Ok(())
    }

    #[test]
    fn reconciliation_observes_completion_only_after_provider_settles() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE task_owners(task_id,owner_ref,epoch);
             CREATE TABLE runtime_tasks(task_id,state,revision);
             CREATE TABLE runtime_events(task_id,actor,type,payload_json);
             CREATE TABLE trusted_channels(task_id,channel_id,owner_epoch,role,revoked_at);
             INSERT INTO task_owners VALUES ('t','owner',1);
             INSERT INTO runtime_tasks VALUES ('t','RECONCILING',2);
             INSERT INTO runtime_events VALUES ('t','runtime','OUTCOME_PROVIDER_STARTED',json_object('channel_id','c'));
             INSERT INTO trusted_channels VALUES ('t','c',1,'outcome-provider',NULL);",
        )?;
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let decide = |revision| {
            DriverStep::before_boundary(&db, "t", &owner, (TaskState::Reconciling, revision))
        };
        assert!(matches!(
            decide(1)?,
            BoundaryDecision::Return(DriverStep::Recheck {
                reason: RecheckReason::BoundaryChanged,
                ..
            })
        ));
        assert!(matches!(
            decide(2)?,
            BoundaryDecision::Return(DriverStep::Wait {
                reason: WaitReason::Obstacle,
                ..
            })
        ));
        db.execute("UPDATE trusted_channels SET revoked_at=1", [])?;
        assert!(matches!(decide(2)?, BoundaryDecision::ObserveCompletion));
        Ok(())
    }

    #[test]
    fn checkout_observation_cannot_open_a_resolver_for_a_new_revision() -> CoreResult<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE task_owners(task_id,owner_ref,epoch);
             CREATE TABLE runtime_tasks(task_id,state,revision);
             INSERT INTO task_owners VALUES ('t','owner',1);
             INSERT INTO runtime_tasks VALUES ('t','EXECUTING',2);",
        )?;
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        assert!(matches!(
            DriverStep::after_execution_checkout(&db, "t", &owner, 1)?,
            Some(DriverStep::Recheck {
                reason: RecheckReason::ExecutionCheckoutChanged,
                revision: 1
            })
        ));
        db.execute("UPDATE task_owners SET epoch=2", [])?;
        assert!(matches!(
            DriverStep::after_execution_checkout(&db, "t", &owner, 2),
            Err(CoreError::Refused("stale_owner"))
        ));
        Ok(())
    }

    #[test]
    fn one_decision_for_every_admission_combination() {
        for state in [TaskState::Executing, TaskState::Reviewing] {
            for held in [false, true] {
                for retry in [None, Some(123.0)] {
                    for ready in [false, true] {
                        let batch = if ready {
                            vec![json!({"assignment_ref":"ready"})]
                        } else {
                            vec![]
                        };
                        match DriverStep::admission("t", state, 7, batch, held, retry) {
                            DriverStep::Dispatch {
                                revision: 7,
                                assignments,
                                ..
                            } => assert!(ready && assignments.len() == 1),
                            DriverStep::Wait {
                                revision: Some(7),
                                reason,
                                retry_at,
                                ..
                            } => {
                                assert!(!ready && (held || retry.is_some()));
                                assert_eq!(retry_at, retry);
                                assert_eq!(
                                    reason,
                                    if held {
                                        WaitReason::WriteConflict
                                    } else {
                                        WaitReason::Retry
                                    }
                                );
                            }
                            DriverStep::Observe(Observation::WriteBlocker {
                                revision: 7, ..
                            }) => {
                                assert!(!ready && !held && retry.is_none())
                            }
                            other => panic!("unexpected admission {other:?}"),
                        }
                    }
                }
            }
        }
    }
}

use cortex_core::{
    lifecycle::driver_step::{DriverStep, Observation, WaitReason},
    TaskState,
};
use serde_json::{json, Value};

pub(super) fn into_value(step: DriverStep) -> Value {
    match step {
        DriverStep::Dispatch {
            state,
            revision,
            assignments,
        } => json!({
            "state": state,
            "revision": revision,
            "assignments": assignments,
            "writeConflict": false,
            "retryNotBefore": null,
        }),
        DriverStep::Wait {
            state,
            revision,
            reason,
            retry_at,
            ..
        } => {
            let mut view = json!({"state": state, "assignments": []});
            if let Some(revision) = revision {
                view["revision"] = json!(revision);
            }
            if let Some(deadline) = retry_at {
                view["retryNotBefore"] = json!(deadline);
            }
            let flag = match reason {
                WaitReason::Steering => "steeringWait",
                WaitReason::ReleaseQualification => {
                    return json!({"state": state, "releaseQualificationWait": true});
                }
                WaitReason::JobWatch => "jobWatchWait",
                WaitReason::DependencyDecision => "dependencyDecisionWait",
                WaitReason::Preserved => "preservedWait",
                WaitReason::Verification => "verificationRunning",
                WaitReason::PeerYield => "peerYieldHold",
                WaitReason::PeerTask => "peerTaskWait",
                WaitReason::Checkout { decision } => {
                    if !matches!(state, TaskState::Planning | TaskState::Reconciling) {
                        view["checkoutDecisionWait"] = json!(decision);
                        view["retryNotBefore"] = json!(retry_at);
                    }
                    "checkoutWait"
                }
                WaitReason::SharedConflictSettled => "obstacleWait",
                WaitReason::Obstacle => {
                    if revision.is_some() {
                        view["retryNotBefore"] = json!(retry_at);
                    }
                    "obstacleWait"
                }
                WaitReason::Retry => {
                    view["retryNotBefore"] = json!(retry_at);
                    view["writeConflict"] = json!(false);
                    return view;
                }
                WaitReason::WriteConflict => {
                    if revision.is_some() {
                        view["retryNotBefore"] = json!(retry_at);
                    }
                    "writeConflict"
                }
                WaitReason::VerificationEnvironment { remaining, recheck } => {
                    view["retryInSeconds"] = json!(remaining.as_secs());
                    view["recheck"] = json!(recheck);
                    "verificationWait"
                }
            };
            view[flag] = json!(true);
            view
        }
        DriverStep::Observe(Observation::WriteBlocker {
            state, revision, ..
        }) => json!({
            "state": state,
            "revision": revision,
            "assignments": [],
            "writeConflict": false,
            "retryNotBefore": null,
        }),
        DriverStep::Hold { state } => {
            json!({"state": state, "assignments": [], "automaticHold": true})
        }
        DriverStep::SharedConflict {
            state,
            revision,
            conflict,
        } => json!({
            "state": state,
            "revision": revision,
            "assignments": [],
            "sharedConflict": conflict,
        }),
        DriverStep::Recheck { .. } => json!({"recheck": true}),
        DriverStep::Continue {
            state, coordinator, ..
        } => {
            let mut view = json!({"state": state});
            if coordinator {
                view["coordinator"] = json!(true);
            }
            view
        }
        DriverStep::Stop { state, .. } => json!({"state": state}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_step_preserves_batch_and_wait_fields() {
        let state = TaskState::Executing;
        let item = json!({"assignment_ref":"ready"});
        assert_eq!(
            into_value(DriverStep::admission(
                "t",
                state,
                3,
                vec![item.clone()],
                true,
                None
            )),
            json!({"state":state,"revision":3,"assignments":[item],"writeConflict":false,"retryNotBefore":null})
        );
        assert_eq!(
            into_value(DriverStep::admission(
                "t",
                state,
                3,
                vec![],
                true,
                Some(12.5)
            )),
            json!({"state":state,"revision":3,"assignments":[],"writeConflict":true,"retryNotBefore":12.5})
        );
        assert_eq!(
            into_value(DriverStep::Recheck {
                reason: cortex_core::lifecycle::driver_step::RecheckReason::VerificationRecorded,
                revision: 3
            }),
            json!({"recheck":true})
        );
    }
}

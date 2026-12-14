//! The rest of an owner's Finish after Cortex brought the moved target into the task
//! branch (`integration::finish_update`). The owner's confirmation stays armed on the
//! merge record; once the fresh result has passed the runtime's mandatory independent
//! review and verification, the pass accepts it under that confirmation (the machine
//! checks that it differs from the accepted result only by the target merge and its
//! conflict resolution) and runs the same squash with the recorded choices. Both are the
//! existing owner transitions; every decision is recorded as a runtime event.
use crate::{machine::merge_control, Service};
use serde_json::{json, Value};

fn pending(record: &Value) -> bool {
    // A stopped merge may still show the original Ready to merge until
    // conflict resolution finishes and clears that status.
    record["archive"].is_null()
        && record["archiveHold"].is_null()
        && record["purged"] != true
        && record["merge"]["queuedSquash"].is_null()
        && !matches!(
            record["status"].as_str(),
            Some("done" | "closed_unverified")
        )
        && (record["status"] != "ready_to_merge"
            || record["merge"]["finished"] != true
            || merge_control::finish_accepted(record))
}

/// A fresh result the confirmation may finish: the merge Finish started is finished and
/// its fresh checks were requested, and the runtime holds a completed result.
pub(super) fn due(record: &Value, runtime: Option<&Value>) -> bool {
    let merge = &record["merge"];
    pending(record)
        && record["conflict"].as_str().is_none_or(|c| c == "none")
        && merge["finished"] == true
        && merge["freshChecks"]["state"] == "requested"
        && runtime.is_some_and(|t| t["phase"] == "result")
}

/// That result (the owner's presented task facts) passed the runtime's review and
/// verification with nothing left open.
pub(super) fn passed(facts: &Value) -> bool {
    let actions = &facts["reviewActions"];
    actions["accept"] == true
        && actions["acknowledgeOpenChecks"] != true
        && facts["result"]["digest"].is_string()
        && facts["result"]["sourceVersion"].is_string()
}

impl Service {
    /// Keep the project live while the board shows an armed, unfinished update.
    /// After a write the next pass observes completion or a new update cycle.
    pub(super) async fn finish_confirmations(&self, project: &str, product: &Value) -> bool {
        let armed: Vec<(String, Value)> = product["tasks"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, record)| pending(record))
            .filter_map(|(id, record)| {
                merge_control::finish_confirmation(record).map(|c| (id.clone(), c.clone()))
            })
            .collect();
        if armed.is_empty() {
            return false;
        }
        let Ok(tasks) = self.native_tasks(project).await else {
            return true;
        };
        for (task, confirmation) in armed {
            let record = &product["tasks"][&task];
            if !due(record, tasks.get(&task)) {
                continue;
            }
            // Acceptance is durable before integration. After interruption, use
            // that exact acceptance and the original integration request key.
            let digest = if merge_control::finish_accepted(record) {
                record["acceptance"]["digest"].clone()
            } else {
                let Ok(facts) = self
                    .product_call(
                        "product.facts",
                        project,
                        json!({"scoped":true,"taskIds":[task]}),
                    )
                    .await
                else {
                    continue;
                };
                let presented = &facts["product"]["tasks"][&task];
                if !passed(presented) {
                    continue;
                }
                let result = &presented["result"];
                if self
                    .product_call(
                        "product.task",
                        project,
                        json!({"taskId":task,"action":"accept","digest":result["digest"],
                            "version":result["sourceVersion"],"finishConfirmation":confirmation["ref"]}),
                    )
                    .await
                    .is_err()
                {
                    continue;
                }
                result["digest"].clone()
            };
            let finished = self
                .product_call(
                    "product.integrate",
                    project,
                    merge_control::finish_squash_request(&task, &digest, &confirmation),
                )
                .await;
            // A queued squash takes over this same confirmation and cycle.
            if matches!(&finished, Ok(r) if r["done"] == true || r["updating"] == true || r["queued"] == true)
            {
                continue;
            }
            let root = self
                .state
                .lock()
                .await
                .projects
                .iter()
                .find(|p| p.project_id == project)
                .map(|p| p.canonical_root.clone());
            if let Some(root) = root {
                let reason = match &finished {
                    Err(error) => error.to_string(),
                    Ok(_) => "finish_not_completed".to_owned(),
                };
                let state = self.config.state_dir.clone();
                let (project, task) = (project.to_owned(), task.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    merge_control::release_finish_confirmation(
                        &root,
                        &state,
                        &project,
                        &task,
                        &confirmation,
                        &reason,
                    )
                })
                .await;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{due, merge_control, passed};
    use serde_json::json;

    #[test]
    fn finish_resumes_only_its_own_runtime_acceptance_until_queued() {
        let result = json!({"phase":"result"});
        let confirmation = json!({"ref":"fc-1","cycle":2,"state":"armed","targetBranch":"main",
            "message":"Finish","deleteWorktree":false});
        let record = json!({"status":"ready_to_merge",
            "merge":{"finished":true,"freshChecks":{"state":"requested"},
                "finishUpdate":{"confirmation":confirmation}},
            "acceptance":{"digest":"d","acceptedBy":"runtime","finishConfirmation":"fc-1"}});
        assert!(due(&record, Some(&result)));
        let resumed = merge_control::finish_squash_request(
            "t1",
            &record["acceptance"]["digest"],
            merge_control::finish_confirmation(&record).unwrap(),
        );
        assert_eq!(resumed["requestId"], "fc-1-2");
        assert_eq!(resumed["digest"], "d");
        for (field, value) in [
            ("acceptedBy", json!("owner")),
            ("finishConfirmation", json!("fc-other")),
        ] {
            let mut changed = record.clone();
            changed["acceptance"][field] = value;
            assert!(!due(&changed, Some(&result)));
        }
        for state in ["waiting", "released", "unknown"] {
            let mut queued = record.clone();
            queued["merge"]["queuedSquash"] = json!({"ref":"qs-1","state":state});
            assert!(!due(&queued, Some(&result)));
        }
    }

    #[test]
    fn only_a_reviewed_and_verified_fresh_result_of_the_update_is_finished() {
        let record = json!({"conflict":"none","archive":null,
            "merge":{"finished":true,"freshChecks":{"state":"requested"}}});
        let result = json!({"digest":"d","sourceVersion":"3"});
        assert!(passed(
            &json!({"reviewActions":{"accept":true},"result":result})
        ));
        assert!(!passed(
            &json!({"reviewActions":{"accept":false},"result":result})
        ));
        assert!(!passed(
            &json!({"reviewActions":{"accept":true,"acknowledgeOpenChecks":true},"result":result})
        ));
        let phase = json!({"phase":"result"});
        assert!(due(&record, Some(&phase)));
        // Still running (the repair cycle), or not run at all.
        assert!(!due(&record, Some(&json!({"phase":"running"}))));
        assert!(!due(&record, None));
        let changes: [fn(&mut serde_json::Value); 4] = [
            |r| r["merge"]["freshChecks"]["state"] = json!("not_requested"),
            |r| r["merge"]["finished"] = json!(false),
            |r| r["status"] = json!("ready_to_merge"),
            |r| r["conflict"] = json!("resolving"),
        ];
        for (n, change) in changes.iter().enumerate() {
            let mut changed = record.clone();
            change(&mut changed);
            assert!(!due(&changed, Some(&phase)), "case {n}");
        }
    }
}

//! The rest of an owner's Finish after Cortex brought the moved target into the task
//! branch (`integration::finish_update`). The owner's confirmation stays armed on the
//! merge record; once the fresh result has passed the runtime's mandatory independent
//! review and verification, the pass accepts it under that confirmation (the machine
//! checks that it differs from the accepted result only by the target merge and its
//! conflict resolution) and runs the same squash with the recorded choices. Both are the
//! existing owner transitions; every decision is recorded as a runtime event.
use crate::Service;
use serde_json::{json, Value};

/// A fresh result the confirmation may finish: the merge Finish started is finished and
/// its fresh checks were requested, and the runtime holds a completed result.
pub(super) fn due(record: &Value, runtime: Option<&Value>) -> bool {
    let merge = &record["merge"];
    !matches!(
        record["status"].as_str(),
        Some("ready_to_merge" | "done" | "closed_unverified")
    ) && record["archive"].is_null()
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
    pub(super) async fn finish_confirmations(&self, project: &str, product: &Value) {
        let armed: Vec<(String, Value)> = product["tasks"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, record)| {
                crate::machine::merge_control::finish_confirmation(record)
                    .map(|c| (id.clone(), c.clone()))
            })
            .collect();
        if armed.is_empty() {
            return;
        }
        let Ok(tasks) = self.native_tasks(project).await else {
            return;
        };
        for (task, confirmation) in armed {
            let record = &product["tasks"][&task];
            if !due(record, tasks.get(&task)) {
                continue;
            }
            // The same result facts the owner's review reads.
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
            let (digest, version) = (
                &presented["result"]["digest"],
                &presented["result"]["sourceVersion"],
            );
            let reference = confirmation["ref"].as_str().unwrap_or_default().to_owned();
            // Refused: the result changed or is not acceptable for the runtime. A
            // definitive refusal released the confirmation; the owner then decides.
            if self
                .product_call(
                    "product.task",
                    project,
                    json!({"taskId":task,"action":"accept","digest":digest,
                        "version":version,"finishConfirmation":reference}),
                )
                .await
                .is_err()
            {
                continue;
            }
            let finished = self
                .product_call(
                    "product.integrate",
                    project,
                    json!({"taskId":task,"method":"squash","confirmed":true,
                        "digest":digest,"targetBranch":confirmation["targetBranch"],
                        "message":confirmation["message"],"deleteWorktree":confirmation["deleteWorktree"],
                        "finishConfirmation":reference,
                        "requestId":format!("{reference}-{}", confirmation["cycle"])}),
                )
                .await;
            // Merged, or the target moved again and its next update started under the same
            // confirmation. Anything else leaves the accepted result for the owner.
            if matches!(&finished, Ok(r) if r["done"] == true || r["updating"] == true) {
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
                    crate::machine::merge_control::release_finish_confirmation(
                        &root, &state, &project, &task, &reference, &reason,
                    )
                })
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{due, passed};
    use serde_json::json;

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

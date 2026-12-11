//! The rest of an owner's Finish that waited for another task's files. The squash into
//! the target checkout was confirmed while a task was still writing files it changes
//! (`machine::integration::beside`); every pass of the project repeats the same squash
//! with the recorded choices, and the wake on a runtime task event reaches it as soon as
//! that task releases its files. Still overlapping, it stays queued; any other outcome
//! ends the queue and is recorded on the task.
use crate::Service;
use serde_json::{json, Value};

impl Service {
    /// Runs the squashes whose files were released. Returns whether any still waits.
    pub(super) async fn queued_squashes(&self, project: &str, product: &Value) -> bool {
        let queued: Vec<(String, Value)> = product["tasks"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, record)| {
                record["archive"].is_null()
                    && !matches!(
                        record["status"].as_str(),
                        Some("done" | "closed_unverified")
                    )
            })
            .filter_map(|(id, record)| {
                crate::machine::merge_control::queued_squash(record).map(|q| (id.clone(), q.clone()))
            })
            .collect();
        let mut waiting = false;
        for (task, queued) in queued {
            let reference = queued["ref"].as_str().unwrap_or_default().to_owned();
            let attempt = queued["attempts"].as_u64().unwrap_or(0);
            let reply = self
                .product_call(
                    "product.integrate",
                    project,
                    json!({"taskId":task,"method":"squash","confirmed":true,
                        "digest":queued["digest"],"targetBranch":queued["targetBranch"],
                        "message":queued["message"],"deleteWorktree":queued["deleteWorktree"],
                        "requestId":format!("{reference}-{}", self.queued_attempt(&reference, attempt))}),
                )
                .await;
            match &reply {
                Ok(r) if r["queued"] == true => {
                    waiting = true;
                    continue;
                }
                Ok(r) if r["done"] == true => continue,
                _ => {}
            }
            let reason = match &reply {
                Err(error) => error.to_string(),
                Ok(_) => "squash_not_completed".to_owned(),
            };
            let root = self
                .state
                .lock()
                .await
                .projects
                .iter()
                .find(|p| p.project_id == project)
                .map(|p| p.canonical_root.clone());
            if let Some(root) = root {
                let state = self.config.state_dir.clone();
                let (project, task) = (project.to_owned(), task.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    crate::machine::merge_control::release_queued_squash(
                        &root, &state, &project, &task, &reference, &reason,
                    )
                })
                .await;
            }
        }
        waiting
    }
    /// A request identity unique to each try of one queued squash (a request that ended
    /// uncertainly is never replayed as a new decision).
    fn queued_attempt(&self, _reference: &str, attempt: u64) -> u64 {
        attempt + std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
}

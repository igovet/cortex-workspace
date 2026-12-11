//! Finish while the target moved on. The owner's confirmation of a squash of the
//! task's own worktree commits the accepted result (`commit_accepted`), then brings
//! the target into the task branch with one merge; the target is never changed here.
//! Nothing reaches the target unverified: a clean merge is recorded as a finished task
//! merge whose fresh review and verification the runtime requests from the task's
//! coordinator, and a stopped merge stays in the task worktree and is handed to that
//! coordinator, which resolves mechanical conflicts itself and asks the owner in the
//! task conversation when a conflict needs a product decision. Finish is available
//! again once the fresh result is ready.
use super::{conflicts, effects};
use crate::machine::{context, git::Git, native::*, settings, task_merge};
use cortex_core::OpenMode;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::path::Path;

/// The runtime revision the fresh result must come after (`task_merge::fresh_needed`).
fn runtime_floor(root: &Path, project: &str, task: &str) -> Value {
    let Ok(Some(store)) = context::open(root, OpenMode::LiveReadOnly) else {
        return Value::Null;
    };
    store
        .read(|db| {
            Ok(db
                .query_row(
                    "SELECT e.runtime_task_id, r.revision FROM workspace_tasks w
                     JOIN workspace_executions e ON e.execution_id=w.execution_id AND e.task_id=w.task_id
                     JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
                     WHERE w.project_id=? AND w.task_id=?",
                    (project, task),
                    |r| Ok(json!({"task":r.get::<_, String>(0)?,"revision":r.get::<_, i64>(1)?})),
                )
                .optional()?)
        })
        .ok()
        .flatten()
        .unwrap_or(Value::Null)
}

pub(super) async fn bring_in(
    plan: &effects::Plan<'_>,
    product: &mut Value,
    git: &mut Git,
) -> Result<Value> {
    let path = plan.path;
    let target = plan.target;
    let head = git
        .out(path, &["rev-parse", "HEAD"])
        .await?
        .trim()
        .to_owned();
    if git.tracked_dirty(path).await? {
        return Err(refuse(
            "dirty_checkout",
            "The task's worktree has uncommitted changes besides the accepted result, so the target was not brought in. Nothing was merged.",
        ));
    }
    let target_revision = super::update::target_revision(path, target, git).await?;
    let before = task_merge::abort_snapshot(path, git).await?;
    let marker = json!({"target":target,"targetRevision":target_revision,"at":now_ms()});
    // A merge commit even when Git could fast-forward: the finished-merge record names
    // the task head and the target revision as its two parents.
    let merged = git
        .success(
            path,
            &[
                "merge",
                "--no-ff",
                "--no-autostash",
                "--no-edit",
                "-m",
                &format!("Update task branch from {target}"),
                "--",
                &target_revision,
            ],
        )
        .await?;
    if !merged {
        let (stop, other) = git.merge_marker(path).await?;
        if other || !stop.try_exists()? {
            if git.out(path, &["rev-parse", "HEAD"]).await?.trim() == head {
                return Err(refuse(
                    "git_failed",
                    format!("Git could not bring {target} into the task branch; nothing was changed and {target} was not touched. Inspect the task's worktree in Git, for example an untracked file in the way, then confirm again."),
                ));
            }
            return Err(refuse("integration_unknown", "Git may have changed the task branch. Inspect it in Git before requesting another action; nothing was retried."));
        }
        let mut merge = conflicts::retain(
            path,
            plan.source,
            target,
            &product["tasks"][plan.task],
            &head,
            &target_revision,
            before,
            git,
        )
        .await?;
        merge["finishUpdate"] = marker;
        let n = merge["files"].as_array().map_or(0, Vec::len);
        let conflict_id = merge["conflictId"].clone();
        let record = &mut product["tasks"][plan.task];
        record["requiresFreshResult"] = effects::fresh(plan);
        record["conflict"] = json!("conflict");
        record["merge"] = merge;
        record["acceptance"] = Value::Null;
        record["automaticReady"] = json!(false);
        effects::save(plan, product)?;
        return Ok(json!({
            "done": false, "updating": true, "handback": "conflict", "conflictId": conflict_id,
            "reason": format!(
                "{target} moved on, and bringing it into the task branch stopped at {n} conflicting file{}. Cortex is updating the task: its coordinator resolves the conflict and asks you in the conversation only if a product decision is needed. {target} was not changed. Finish is available again when the new result is ready.",
                if n == 1 { "" } else { "s" }
            ),
        }));
    }
    super::update::verify_merged(path, &target_revision, git).await?;
    let merged_head = git
        .out(path, &["rev-parse", "HEAD"])
        .await?
        .trim()
        .to_owned();
    let record = &mut product["tasks"][plan.task];
    record["merge"] = json!({
        "kind":"update","source":target,"into":plan.source,"startedAt":now_ms(),
        "handedAt":null,"finishedAt":null,"guidance":null,"step":0,"failure":null,
        "finished":false,"files":[],"clean":[],"checks":[],
        "before":{"status":"ready_to_merge","acceptance":record["acceptance"],"result":null,
            "digest":null,"requiresFreshResult":record["requiresFreshResult"],"abortSnapshot":before},
        "conflictId":settings::unique(),"sourceRevision":head,"targetRevision":target_revision,
        "gitState":"completed","finishUpdate":marker,
    });
    task_merge::finished(
        record,
        merged_head,
        "cortex",
        runtime_floor(plan.root, plan.project, plan.task),
    );
    let conflict_id = record["merge"]["conflictId"].clone();
    effects::save(plan, product)?;
    Ok(json!({
        "done": false, "updating": true, "handback": "fresh_checks", "conflictId": conflict_id,
        "reason": format!(
            "{target} moved on, so Cortex brought it into the task branch without conflicts and is running fresh review and verification of the updated result. {target} was not changed. Finish is available again when the new result is ready."
        ),
    }))
}

/// What the coordinator is told when the runtime hands it a merge started by Finish.
pub(crate) fn guidance(target: &str) -> String {
    format!(
        "The owner confirmed Finish while {target} had moved ahead, so Cortex started bringing {target} into this task branch. Resolve every conflict so that both the task's accepted change and the new {target} work are kept. Resolve purely mechanical conflicts (formatting, imports, independent additions, moved or renamed code) yourself without asking. Only when both sides changed the same behaviour and choosing the correct logic is a product decision, ask the owner in the task conversation: name the affected files, say what the task side does and what the {target} side does, and give your recommendation; then resolve as answered. After the merge is resolved, Cortex requests fresh review and verification of the merged result before it can be finished."
    )
}

/// The next runtime request for a merge that Finish started, or `None` when nothing is
/// owed: hand a stopped merge to the coordinator once, or request fresh review and
/// verification of a finished one once. Each request has a fixed identity, so a repeat
/// is answered from the recorded request instead of being sent again.
pub(crate) fn next_request(record: &Value, project: &str, execution: &str) -> Option<Value> {
    let merge = &record["merge"];
    let target = merge["finishUpdate"]["target"].as_str()?;
    let id = merge["conflictId"].as_str()?;
    if record["archive"].is_object()
        || matches!(
            record["status"].as_str(),
            Some("done" | "closed_unverified")
        )
    {
        return None;
    }
    if merge["finished"] != true
        && record["conflict"] == "conflict"
        && merge["handoff"].is_null()
        && merge["gitState"] == "stopped"
    {
        return Some(json!({
            "projectId":project,"executionId":execution,"action":"handoff_merge",
            "requestId":format!("finish-update-{id}"),"conflictId":id,"text":guidance(target),
        }));
    }
    if merge["finished"] == true && merge["freshChecks"]["state"] == "not_requested" {
        return Some(json!({
            "projectId":project,"executionId":execution,"action":"request_merge_checks",
            "requestId":format!("finish-checks-{id}"),"conflictId":id,
        }));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_finish_update_is_handed_to_the_coordinator_once() {
        let mut record = json!({"status":"ready_to_merge","conflict":"conflict","merge":{
            "conflictId":"c1","gitState":"stopped","finished":false,"handoff":null,
            "finishUpdate":{"target":"dev"}}});
        let request = next_request(&record, "p", "e").unwrap();
        assert_eq!(request["action"], "handoff_merge");
        assert_eq!(request["requestId"], "finish-update-c1");
        assert_eq!(request["conflictId"], "c1");
        let text = request["text"].as_str().unwrap();
        // The owner question route: files, both sides and a recommendation.
        for part in [
            "affected files",
            "task side",
            "dev side",
            "recommendation",
            "mechanical",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // The guidance is plain text: no write rule the steering parser would refuse.
        assert!(cortex_core::lifecycle::steering::parse_denials(text)
            .unwrap()
            .is_empty());
        assert!(cortex_core::lifecycle::steering::parse_lifts(text)
            .unwrap()
            .is_empty());
        record["merge"]["handoff"] = json!({"state":"active"});
        assert!(next_request(&record, "p", "e").is_none());
    }

    #[test]
    fn a_finished_finish_update_requests_fresh_checks_once() {
        let mut record = json!({"conflict":"none","merge":{
            "conflictId":"c2","gitState":"completed","finished":true,
            "freshChecks":{"state":"not_requested","revision":"abc"},
            "finishUpdate":{"target":"dev"}}});
        let request = next_request(&record, "p", "e").unwrap();
        assert_eq!(request["action"], "request_merge_checks");
        assert_eq!(request["requestId"], "finish-checks-c2");
        record["merge"]["freshChecks"]["state"] = json!("requested");
        assert!(next_request(&record, "p", "e").is_none());
        // Only a merge that Finish started continues on its own.
        record["merge"]["freshChecks"]["state"] = json!("not_requested");
        record["merge"]
            .as_object_mut()
            .unwrap()
            .remove("finishUpdate");
        assert!(next_request(&record, "p", "e").is_none());
    }
}

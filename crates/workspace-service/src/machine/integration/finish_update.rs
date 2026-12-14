//! Finish while the target moved on. The owner's confirmation of a squash of the
//! task's own worktree commits the accepted result (`commit_accepted`), then brings
//! the target into the task branch with one merge; the target is never changed here.
//! Nothing reaches the target unverified: a clean merge is recorded as a finished task
//! merge whose fresh review and verification the runtime requests from the task's
//! coordinator, and a stopped merge stays in the task worktree and is handed to that
//! coordinator, which resolves mechanical conflicts itself and asks the owner in the
//! task conversation when a conflict needs a product decision. Finish is available
//! again once the fresh result is ready.
//!
//! The owner's confirmation itself stays armed on the merge record
//! (`merge.finishUpdate.confirmation`): when the fresh result passes the runtime's
//! mandatory review and verification and differs from the accepted result only by the
//! target merge and its conflict resolution, the runtime accepts it under that
//! confirmation and runs the same squash (see `native_driver::sprints`). Any other
//! change, an owner answer other than the coordinator's recommendation, or a target that
//! keeps moving releases it, and the owner accepts and finishes as usual.
use super::{conflicts, effects};
use crate::machine::{context, git::Git, native::*, settings, task_merge};
use cortex_core::OpenMode;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::path::Path;

/// How many times one Finish confirmation brings a moving target in before the owner
/// decides again.
pub(crate) const CONFIRMATION_CYCLES: u64 = 2;
/// The event that records each decision about an owner's Finish confirmation.
pub(crate) const CONFIRMATION_EVENT: &str = "WORKSPACE_FINISH_CONFIRMATION";

/// The armed owner confirmation of a merge that Finish started, if any.
pub(crate) fn armed(record: &Value) -> Option<&Value> {
    let confirmation = &record["merge"]["finishUpdate"]["confirmation"];
    (confirmation["state"] == "armed" && confirmation["ref"].is_string()).then_some(confirmation)
}

/// One integration identity per update, including recovery after acceptance.
pub(crate) fn squash_request(task: &str, digest: &Value, confirmation: &Value) -> Value {
    let reference = confirmation["ref"].as_str().unwrap_or_default();
    json!({"taskId":task,"method":"squash","confirmed":true,
        "digest":digest,"targetBranch":confirmation["targetBranch"],
        "message":confirmation["message"],"deleteWorktree":confirmation["deleteWorktree"],
        "finishConfirmation":reference,
        "requestId":format!("{reference}-{}", confirmation["cycle"])})
}

/// Only an acceptance written by the runtime for this exact armed update
/// permits resuming a squash without another owner decision.
pub(crate) fn accepted(record: &Value) -> bool {
    let Some(confirmation) = armed(record) else {
        return false;
    };
    let acceptance = &record["acceptance"];
    record["status"] == "ready_to_merge"
        && record["archive"].is_null()
        && record["archiveHold"].is_null()
        && record["purged"] != true
        && record["merge"]["finished"] == true
        && record["merge"]["freshChecks"]["state"] == "requested"
        && record["conflict"].as_str().is_none_or(|c| c == "none")
        && acceptance["acceptedBy"] == "runtime"
        && acceptance["finishConfirmation"] == confirmation["ref"]
        && acceptance["digest"].is_string()
        && matches!(
            confirmation["cycle"].as_u64(),
            Some(1..=CONFIRMATION_CYCLES)
        )
}

/// The queue uses its own dispatch key but keeps the original Finish choices
/// and cycle. Revalidate both against the saved record before Git admission.
pub(super) fn validate_squash(record: &Value, params: &Value) -> Result<()> {
    if !accepted(record) {
        return Err(super::stale());
    }
    let confirmation = &record["merge"]["finishUpdate"]["confirmation"];
    let task = params["taskId"].as_str().ok_or_else(super::malformed)?;
    let mut expected = squash_request(task, &record["acceptance"]["digest"], confirmation);
    if let Some(queued) = super::beside::waiting(record) {
        if queued["finishCycle"] != confirmation["cycle"] {
            return Err(super::stale());
        }
        expected["queuedSquashRef"] = queued["ref"].clone();
        expected["requestId"] = queued["requestId"].clone();
    }
    if *params != expected {
        return Err(super::stale());
    }
    Ok(())
}

/// Record a decision about a Finish confirmation as a runtime event of the task.
/// Returns the event id; `None` when the task has no runtime record to hold it.
pub(crate) fn record_decision(
    root: &Path,
    project: &str,
    task: &str,
    payload: Value,
) -> Option<i64> {
    let store = context::open(root, OpenMode::RuntimeValidate)
        .ok()
        .flatten()?;
    store
        .write(|db| {
            let runtime: Option<String> = db
                .query_row(
                    "SELECT e.runtime_task_id FROM workspace_tasks w JOIN workspace_executions e
                     ON e.execution_id=w.execution_id AND e.task_id=w.task_id
                     WHERE w.project_id=? AND w.task_id=?",
                    (project, task),
                    |r| r.get(0),
                )
                .optional()?;
            match runtime {
                Some(runtime) => Ok(Some(cortex_core::lifecycle::event_tx(
                    db,
                    &runtime,
                    CONFIRMATION_EVENT,
                    payload,
                )?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

/// The owner's Finish confirmation for this update: kept armed for the fresh result, the
/// next cycle of the same confirmation, or released once the target kept moving.
fn confirmation(plan: &effects::Plan<'_>, record: &Value, head: &str) -> Value {
    let prior = armed(record).filter(|c| plan.params["finishConfirmation"] == c["ref"]);
    let cycle = prior.map_or(1, |c| c["cycle"].as_u64().unwrap_or(1) + 1);
    let reference = prior
        .map(|c| c["ref"].clone())
        .unwrap_or_else(|| json!(format!("fc-{}", settings::unique())));
    let accepted = &record["acceptance"];
    let mut confirmation = json!({
        "ref": reference, "state": "armed", "cycle": cycle, "at": now_ms(),
        "method": "squash", "targetBranch": plan.target, "message": plan.message,
        "deleteWorktree": plan.params["deleteWorktree"] != false,
        "acceptedVersion": prior.map_or(accepted["version"].clone(), |c| c["acceptedVersion"].clone()),
        "acceptedDigest": prior.map_or(accepted["digest"].clone(), |c| c["acceptedDigest"].clone()),
        "acceptedHead": head,
    });
    if cycle > CONFIRMATION_CYCLES {
        confirmation["state"] = json!("released");
        confirmation["reason"] = json!("target_moved_again");
    }
    let decision = if cycle > CONFIRMATION_CYCLES {
        "released"
    } else {
        "armed"
    };
    if let Some(event) = record_decision(
        plan.root,
        plan.project,
        plan.task,
        json!({"decision":decision,"ref":confirmation["ref"],"cycle":cycle,
            "reason":confirmation["reason"],"targetBranch":plan.target}),
    ) {
        confirmation["event"] = json!(event);
    }
    confirmation
}

/// Release only this cycle, and only before a queued squash has taken it over.
pub(crate) fn release(
    root: &Path,
    state: &Path,
    project: &str,
    task: &str,
    expected: &Value,
    reason: &str,
) -> Result<bool> {
    let released = {
        let lock = settings::Lock::new(state, "machine.lock")?;
        settings::idle(state, project, task, &lock)?;
        let mut product = crate::machine::native::product(state, project)?;
        let record = &mut product["tasks"][task];
        if armed(record) != Some(expected) || super::beside::waiting(record).is_some() {
            false
        } else {
            let confirmation = &mut record["merge"]["finishUpdate"]["confirmation"];
            confirmation["state"] = json!("released");
            confirmation["reason"] = json!(reason);
            settings::write_json(&product_path(state, project)?, &product)?;
            true
        }
    };
    if released {
        record_decision(
            root,
            project,
            task,
            json!({"decision":"released","ref":expected["ref"],"reason":reason}),
        );
    }
    Ok(released)
}

/// Why the current task head is more than the accepted result plus the target merge and
/// its conflict resolution, or `None` when it is exactly that. The merge commit must be
/// the recorded one with the accepted head and the target as parents, nothing may be
/// uncommitted, and every path that differs from Git's own automatic merge of the two
/// must be one Git reported as conflicting.
pub(crate) async fn beyond_update(
    path: &Path,
    record: &Value,
    git: &mut Git,
) -> Result<Option<&'static str>> {
    let merge = &record["merge"];
    let (Some(source), Some(target), Some(revision)) = (
        merge["sourceRevision"].as_str(),
        merge["targetRevision"].as_str(),
        merge["freshChecks"]["revision"].as_str(),
    ) else {
        return Ok(Some("merge_record_incomplete"));
    };
    if merge["finished"] != true {
        return Ok(Some("merge_not_finished"));
    }
    let head = git.out(path, &["rev-parse", "HEAD"]).await?;
    if head.trim() != revision {
        return Ok(Some("commits_after_merge"));
    }
    let parents = git
        .out(path, &["show", "-s", "--format=%P", revision])
        .await?;
    if !parents.split_whitespace().eq([source, target]) {
        return Ok(Some("merge_parents_changed"));
    }
    let local = git
        .out(
            path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )
        .await?;
    if !local.is_empty() {
        return Ok(Some("uncommitted_changes"));
    }
    // Git's own merge of the two sides; with conflicts it exits 1 and lists the
    // conflicting paths after the tree.
    let (_, automatic) = git
        .out_any(
            path,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                source,
                target,
            ],
        )
        .await?;
    let mut lines = automatic.lines();
    let Some(tree) = lines.next().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(Some("automatic_merge_unavailable"));
    };
    let conflicted: std::collections::BTreeSet<&str> =
        lines.map(str::trim).filter(|l| !l.is_empty()).collect();
    let differs = git
        .out(
            path,
            &["diff", "--name-only", "--no-renames", tree, revision],
        )
        .await?;
    if differs
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .any(|changed| !conflicted.contains(changed))
    {
        return Ok(Some("changes_beyond_merge"));
    }
    Ok(None)
}

/// Whether the owner answered a question asked since the confirmation was armed with
/// anything but the coordinator's recommended option: that answer may have changed the
/// result, so the owner accepts it himself.
pub(crate) fn owner_answer_changed(
    db: &rusqlite::Connection,
    runtime: &str,
    confirmation: &Value,
) -> cortex_core::CoreResult<bool> {
    let since = confirmation["event"].as_i64().unwrap_or(0);
    let mut answers = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND id>? AND type='USER_ANSWER_RECEIVED' ORDER BY id",
    )?;
    let answers = answers
        .query_map((runtime, since), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for answer in answers {
        let answer: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
        let (Some(question), Some(selected)) = (
            answer["question_id"].as_str(),
            answer["selected_option_index"].as_u64(),
        ) else {
            return Ok(true);
        };
        let asked: Option<String> = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='USER_QUESTION_REQUESTED'
                 AND json_extract(payload_json,'$.question_id')=? ORDER BY id DESC LIMIT 1",
                (runtime, question),
                |r| r.get(0),
            )
            .optional()?;
        let asked: Value = asked
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or(Value::Null);
        let recommended = asked["options"]
            .as_array()
            .and_then(|options| options.get(selected as usize))
            .is_some_and(|option| option["recommended"] == true);
        if !recommended {
            return Ok(true);
        }
    }
    Ok(false)
}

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
    let stopped = !merged;
    if stopped {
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
    }
    let confirmation = confirmation(plan, &product["tasks"][plan.task], &head);
    let then = if confirmation["state"] == "armed" {
        format!("Cortex merges into {target} by itself when the fresh checks pass.")
    } else {
        "Finish is available again when the new result is ready.".to_owned()
    };
    let marker = json!({"target":target,"targetRevision":target_revision,"at":now_ms(),
        "confirmation":confirmation});
    if stopped {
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
                "{target} moved on, and bringing it into the task branch stopped at {n} conflicting file{}. Cortex is updating the task: its coordinator resolves the conflict and asks you in the conversation only if a product decision is needed. {target} was not changed. {then}",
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
            "{target} moved on, so Cortex brought it into the task branch without conflicts and is running fresh review and verification of the updated result. {target} was not changed. {then}"
        ),
    }))
}

/// What the coordinator is told when the runtime hands it a merge started by Finish, or
/// by the owner's Update from the target (`from_update`).
pub(crate) fn guidance(target: &str, from_update: bool) -> String {
    let start = if from_update {
        format!("The owner asked to update this task branch from {target}, and bringing {target} in stopped at conflicts.")
    } else {
        format!("The owner confirmed Finish while {target} had moved ahead, so Cortex started bringing {target} into this task branch.")
    };
    format!(
        "{start} Resolve every conflict so that both the task's accepted change and the new {target} work are kept. Resolve purely mechanical conflicts (formatting, imports, independent additions, moved or renamed code) yourself without asking. Only when both sides changed the same behaviour and choosing the correct logic is a product decision, ask the owner in the task conversation: name the affected files, say what the task side does and what the {target} side does, and give your recommendation; then resolve as answered. After the merge is resolved, Cortex requests fresh review and verification of the merged result before it can be finished."
    )
}

/// The next runtime request for a merge that Finish (or the owner's Update from the
/// target, marked `origin: "update"`) started, or `None` when nothing is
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
            "requestId":format!("finish-update-{id}"),"conflictId":id,
            "text":guidance(target, merge["finishUpdate"]["origin"] == "update"),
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
    fn only_an_answer_with_the_recommended_option_keeps_the_confirmation() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT)",
        )
        .unwrap();
        let event = |kind: &str, payload: Value| {
            db.execute(
                "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('r',?,?)",
                (kind, payload.to_string()),
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let armed = event(CONFIRMATION_EVENT, json!({"decision":"armed"}));
        let confirmation = json!({"ref":"fc-1","state":"armed","event":armed});
        assert!(!owner_answer_changed(&db, "r", &confirmation).unwrap());
        event(
            "USER_QUESTION_REQUESTED",
            json!({"question_id":"q1","options":[
            {"label":"Keep the task's logic","recommended":true},{"label":"Keep dev's logic"}]}),
        );
        event(
            "USER_ANSWER_RECEIVED",
            json!({"question_id":"q1","selected_option_index":0}),
        );
        assert!(!owner_answer_changed(&db, "r", &confirmation).unwrap());
        // Another option, or a written answer, may change the result.
        event(
            "USER_QUESTION_REQUESTED",
            json!({"question_id":"q2","options":[
            {"label":"A","recommended":true},{"label":"B"}]}),
        );
        let other = event(
            "USER_ANSWER_RECEIVED",
            json!({"question_id":"q2","selected_option_index":1}),
        );
        assert!(owner_answer_changed(&db, "r", &confirmation).unwrap());
        let later = json!({"ref":"fc-1","state":"armed","event":other});
        assert!(!owner_answer_changed(&db, "r", &later).unwrap());
        event("USER_ANSWER_RECEIVED", json!({"question_id":"q2"}));
        assert!(owner_answer_changed(&db, "r", &later).unwrap());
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

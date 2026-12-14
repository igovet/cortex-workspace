//! Integration admission and effects: squash merge, pull request and same-branch
//! commit. Admission refuses before any effect; the durable intent precedes Git and
//! nothing is ever delegated to another runtime.
pub(super) mod beside;
pub(super) mod conflicts;
mod effects;
pub(super) mod finish_update;
mod sprint;
mod update;
use super::{
    context,
    git::Git,
    native::*,
    settings::{self, Lock},
    task_facts_git,
    workers::truthy as truth,
};
pub(super) use effects::GitHubRepository;
pub(super) use effects::{commit_accepted, ACCEPTED_DRIFT};
/// Another owner action on a task whose integration is running.
pub(super) const IN_PROGRESS: &str =
    "This task is being merged or its pull request is being created. Wait for it to finish.";
/// Another Git-changing owner action of the same project (a merge, pull request,
/// same-branch commit or merge finish) while one runs.
pub(super) const REPO_BUSY: &str =
    "Another merge, pull request or commit in this project is still running. Try again when it finishes.";
use cortex_core::OpenMode;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{collections::HashSet, path::Path};

/// Saved state or request JSON of a shape the current app never produces.
fn malformed() -> Refused {
    refuse(
        "invalid_request",
        "This integration request or the saved task state is malformed. Refresh the task and try again.",
    )
}
fn stale() -> Refused {
    refuse(
        "stale_result",
        "Review and accept the current result before finishing.",
    )
}
fn unavailable(message: &str) -> Refused {
    refuse("result_unavailable", message)
}

/// Automatic may skip Git only when the task-owned view is complete and empty.
/// In particular, `alreadyInTarget` alone is not enough: missing facts and
/// repair paths must remain owner-visible rather than being treated as a no-op.
fn task_already_landed(facts: &Value) -> bool {
    facts["alreadyInTarget"] == true
        && facts["pendingPaths"]
            .as_array()
            .is_some_and(|paths| paths.is_empty())
        && !facts["repairPaths"].is_array()
}

/// An accepted result with no remaining Git changes needs no attribution to
/// close. This witness authorizes only a no-op, never a commit.
async fn accepted_without_pending_effects(
    root: &Path,
    path: &Path,
    project: &str,
    task: &str,
    target: &str,
    record: &Value,
    git: &mut Git,
) -> Result<bool> {
    let accepted = &record["acceptance"];
    let source = &accepted["commitSource"];
    if source["branch"] != target || !git.operation(path).await?.is_null() {
        return Ok(false);
    }
    let Some(observed) = crate::native_effects::observe_commit(path.to_owned()).await else {
        return Ok(false);
    };
    if source["head"] != observed.head
        || source["content"] != observed.content
        || accepted["digest"] != observed.digest
        || observed.branch != target
    {
        return Ok(false);
    }
    if git.matches_clean_tree(path, &observed).await == Some(true) {
        return Ok(true);
    }
    if path != root || record["checkout"]["kind"] != "main" {
        return Ok(false);
    }
    let Some(store) = context::open(root, OpenMode::LiveReadOnly)? else {
        return Ok(false);
    };
    store.read(|db| {
        use rusqlite::OptionalExtension;
        let runtime: Option<String> = db.query_row(
            "SELECT e.runtime_task_id FROM workspace_tasks w JOIN workspace_executions e
             ON w.execution_id=e.execution_id AND w.task_id=e.task_id
             WHERE w.task_id=? AND w.project_id=?",
            (task, project), |r| r.get(0),
        ).optional()?;
        match runtime {
            Some(runtime) => cortex_core::lifecycle::reconciliation::first_baseline_matches_verified_checkout(
                db, &runtime, &observed.digest
            ),
            None => Ok(false),
        }
    }).map_err(context::core)
}
/// A project-folder task shares its folder with other tasks and the owner, so its
/// accepted result is compared on the files it wrote, never on the whole folder.
pub(super) fn own_files_intact_since_acceptance(
    root: &Path,
    project: &str,
    task: &str,
    record: &Value,
    path: &Path,
) -> Result<bool> {
    let Some(store) = context::open(root, OpenMode::LiveReadOnly)? else {
        return Ok(false);
    };
    super::task_facts_work::own_files_intact(
        &store,
        project,
        task,
        path,
        super::task_facts::own_writes(record),
    )
    .map_err(context::core)
}
/// The owner-facing reason a project-folder task's own files no longer match, naming the
/// files (a bounded list) when the record can say which; otherwise `lead` alone.
pub(super) fn own_files_changed_reason(
    root: &Path,
    project: &str,
    task: &str,
    path: &Path,
    lead: &str,
) -> String {
    let named = context::open(root, OpenMode::LiveReadOnly)
        .ok()
        .flatten()
        .and_then(|store| {
            super::task_facts_work::own_files_changed(&store, project, task, path, 5).ok()
        })
        .filter(|(paths, _)| !paths.is_empty());
    match named {
        Some((paths, count)) => {
            let more = count.saturating_sub(paths.len());
            format!(
                "{lead} Files this task wrote were changed by someone else: {}{}.",
                paths.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            )
        }
        None => lead.to_owned(),
    }
}
/// The task's current runtime result, bound to the `digest` the owner reviewed: only a
/// completed execution (no worker still running, nothing paused or failed) whose
/// evidence still matches. `incomplete` is what the owner reads otherwise.
async fn verified_result(
    root: &Path,
    project: &str,
    task: &str,
    digest: &Value,
    record: &Value,
    incomplete: &str,
    automatic: bool,
) -> Result<Value> {
    let Some(store) = context::open(root, OpenMode::LiveReadOnly)? else {
        return Err(unavailable(
            "Activate Cortex and review its runtime result first.",
        ));
    };
    // Exactly the result-state part of retained _facts: a quiet/failed/paused
    // execution is not a completed result. No synthesis/check/receipt is inferred.
    let completed = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(
             SELECT 1 FROM workspace_executions e JOIN workspace_tasks t USING(task_id)
             JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
             JOIN tasks base ON base.id=r.task_id
             JOIN acp_host_sessions s ON s.session_id=e.acp_session_id
             JOIN task_owners o ON o.task_id=r.task_id
             WHERE t.project_id=? AND e.task_id=? AND e.execution_id=t.execution_id
             AND r.state='COMPLETED' AND r.revision>=0 AND (r.blocker IS NULL OR r.blocker='')
             AND base.project_root=? AND s.project_root=base.project_root
             AND s.task_id=r.task_id AND o.epoch=e.owner_epoch
             AND NOT EXISTS(SELECT 1 FROM workspace_starts w
                 WHERE w.execution_id=e.execution_id AND w.state='unknown'))",
                (project, task, root.to_string_lossy().as_ref()),
                |row| row.get::<_, bool>(0),
            )?)
        })
        .map_err(context::core)?;
    if !completed {
        return Err(unavailable(incomplete));
    }
    let execution = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT execution_id FROM workspace_tasks WHERE project_id=? AND task_id=?",
                (project, task),
                |r| r.get::<_, String>(0),
            )?)
        })
        .map_err(context::core)?;
    let checkout = context::owned_checkout(root, project, task)?;
    let source = checkout.as_ref().map_or(root, |w| w.path.as_path());
    let native = super::task_facts::native_observation(source).await;
    super::task_facts::integration_result(
        &store,
        root,
        project,
        &execution,
        digest,
        native.as_deref(),
        record,
        automatic,
    )
}
/// A commit stages a whole file. For a merged assignment worktree, each
/// other member whose verified edits share that file must also be accepted.
async fn verify_parallel_finish(
    root: &Path,
    project: &str,
    task: &str,
    saved: &Value,
) -> Result<HashSet<String>> {
    let Some(store) = context::open(root, OpenMode::LiveReadOnly)? else {
        return Ok(HashSet::new());
    };
    let mut settled = HashSet::new();
    loop {
        let peer = store.read(|db| {
            let runtime: Option<String> = db.query_row(
                "SELECT x.runtime_task_id FROM workspace_tasks d
                 JOIN workspace_executions x ON x.task_id=d.task_id AND x.execution_id=d.execution_id
                 WHERE d.project_id=?1 AND d.task_id=?2",
                (project, task), |row| row.get(0),
            ).optional()?;
            match runtime {
                Some(runtime) => cortex_core::workspace::worktrees::assignments::sprint_unsettled_peer_effect(
                    db, &runtime, &settled,
                ),
                None => Ok(None),
            }
        }).map_err(context::core)?;
        let Some(peer) = peer else {
            return Ok(settled);
        };
        let record = &saved["tasks"][&peer];
        let acceptance = &record["acceptance"];
        let accepted = acceptance.is_object()
            && record["acceptedRevision"].is_string()
            && record["notVerifiedByCortex"] != true
            && record["requiresFreshResult"].is_null()
            && ["failed", "not_run", "unverified"]
                .iter()
                .all(|key| acceptance["open"][key] == 0);
        if accepted && record["status"] == "done" {
            settled.insert(peer);
            continue;
        }
        if accepted
            && record["status"] == "ready_to_merge"
            && verified_result(
                root,
                project,
                &peer,
                &acceptance["digest"],
                record,
                "The other sprint member's current shared-file result is incomplete.",
                true,
            )
            .await
            .is_ok()
        {
            settled.insert(peer);
            continue;
        }
        let title = record["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .unwrap_or("another sprint member");
        return Err(refuse("parallel_sprint_peer_pending", format!(
            "Files in this result also contain changes from {title}. Review, verify and accept that result before committing their shared changes."
        )));
    }
}

/// The recorded address of the pull request created for a task, for the desktop's own
/// opener: only an `https` PR address on the repository currently configured as `origin`.
pub async fn pull_request_address(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
) -> Result<Value> {
    let task = params["pullRequest"].as_str().ok_or_else(malformed)?;
    let saved = super::native::product(state, project)?;
    let integration = &saved["tasks"][task]["integration"];
    if integration["method"] != "pr" {
        return Err(refuse(
            "no_pull_request",
            "No pull request was created for this task from this app.",
        ));
    }
    let Some(url) = integration["url"].as_str() else {
        return Err(refuse(
            "pull_request_unknown",
            "GitHub CLI did not report this pull request's address, so it was not recorded. Find it on GitHub.",
        ));
    };
    if !effects::origin_repository(root, git)
        .await
        .is_ok_and(|repository| repository.pull_request_url(url).is_some())
    {
        return Err(refuse(
            "pull_request_unsafe",
            "The recorded pull request address is not for this repository's current origin, so it was not opened.",
        ));
    }
    Ok(serde_json::json!({ "url": url }))
}
pub async fn run(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
) -> Result<Value> {
    integrate(root, project, state, params, git, false).await
}

/// The sprint's single merge of its shared worktree branch (owner-confirmed).
pub async fn sprint_merge(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
) -> Result<Value> {
    sprint::run(root, project, state, params, git, false).await
}

/// The same merge for the Automatic queue, which declines targets other than the open branch.
pub(super) async fn automatic_sprint_merge(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
) -> Result<Value> {
    sprint::run(root, project, state, params, git, true).await
}

pub(super) async fn automatic(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
) -> Result<Value> {
    integrate(root, project, state, params, git, true).await
}

/// A separate per-task worktree is a valid Automatic sprint checkout only when
/// the saved sprint and its membership agree. This keeps malformed legacy task
/// checkouts on the existing fail-closed path.
fn separate_worktree_sprint_member(saved: &Value, task: &str, sprint_id: &Value) -> bool {
    saved["sprints"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|sprint| {
            sprint["id"] == *sprint_id
                && sprint["checkout"]["kind"] == "worktree"
                && sprint["checkout"]["shared"] == false
                && sprint["taskIds"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == task))
        })
}

fn automatic_member(saved: &Value, task: &str, expected_sprint: &Value, recheck: &Value) -> bool {
    let record = &saved["tasks"][task];
    record["sprintId"] == *expected_sprint
        && record["archive"].is_null()
        && record["archiveHold"].is_null()
        && record["purged"] != true
        && !matches!(
            record["conflict"].as_str(),
            Some("conflict" | "failed" | "resolving")
        )
        && saved["sprints"].as_array().into_iter().flatten().any(|s| {
            s["id"] == *expected_sprint
                && super::product::automatic_sprint(s)
                && (if recheck.is_null() {
                    s["queueState"] == "running"
                } else {
                    s == recheck
                        && s["queueState"] == "paused"
                        && matches!(
                            s["automaticQueue"]["kind"].as_str(),
                            Some("settlement_blocked" | "owner_integration")
                        )
                        && s["automaticQueue"]["taskId"] == task
                        && s["automaticQueue"]["code"].as_str().is_some_and(|code| {
                            !matches!(
                                code,
                                "outcome_unknown"
                                    | "integration_outcome_unknown"
                                    | "integration_failed"
                            )
                        })
                })
                && s["taskIds"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == task))
        })
}

/// The accepted branch is a witness, not an override of a later explicit target.
fn finish_target_unchanged(saved: &Value, record: &Value, sprint_id: &Value, target: &str) -> bool {
    use super::task_review::{finish_branch, finish_sprint};
    finish_branch(&record["targetBranch"]).is_none_or(|branch| branch == target)
        && sprint_id
            .as_str()
            .and_then(|id| finish_sprint(saved, id))
            .is_some_and(|sprint| {
                finish_branch(&sprint["targetBranch"]).is_none_or(|branch| branch == target)
            })
}

/// Automatic finish in a folder without Git, or in a repository without any
/// commit. The accepted result already is the project folder and there is no
/// branch to commit it to, so — like a result
/// whose changes already landed — it reaches Done without any Git effect: the task
/// is closed as is with its acceptance and checks kept (never Not verified). Every
/// gate before this point (current automatic acceptance, completed and verified
/// runtime result, no fresh-result requirement, unchanged project folder) has
/// passed; the saved record and the queue hold are checked again under the machine
/// lock, so a concurrent owner action wins and nothing is written twice.
fn finish_in_place(
    state: &Path,
    project: &str,
    task: &str,
    record: &Value,
    sprint: &Value,
    recheck: &Value,
) -> Result<Value> {
    let _lock = Lock::new(state, "machine.lock")?;
    let mut product = super::native::product(state, project)?;
    if product["tasks"][task] != *record {
        return Err(stale());
    }
    if !automatic_member(&product, task, sprint, recheck) {
        return Ok(json!({"deferred":true}));
    }
    let saved = &mut product["tasks"][task];
    saved["status"] = json!("done");
    saved["doneAt"] = json!(now_ms());
    saved["closedAs"] = json!("as_is");
    saved["notVerifiedByCortex"] = json!(false);
    settings::write_json(&product_path(state, project)?, &product)?;
    Ok(json!({"done":true,"inPlace":true}))
}

/// A task whose accepted result changed no files has nothing to merge: it closes as done
/// (the result is the report) and its task-owned worktree is released.
#[allow(clippy::too_many_arguments)]
fn finish_no_changes(
    root: &Path,
    project: &str,
    state: &Path,
    task: &str,
    record: &Value,
    sprint: &Value,
    recheck: &Value,
    automatic: bool,
) -> Result<Value> {
    {
        let _lock = Lock::new(state, "machine.lock")?;
        let mut product = super::native::product(state, project)?;
        if product["tasks"][task] != *record {
            return Err(stale());
        }
        if automatic && !automatic_member(&product, task, sprint, recheck) {
            return Ok(json!({"deferred":true}));
        }
        let saved = &mut product["tasks"][task];
        saved["status"] = json!("done");
        saved["doneAt"] = json!(now_ms());
        saved["closedAs"] = json!("as_is");
        saved["notVerifiedByCortex"] = json!(false);
        saved["noFileChanges"] = json!(true);
        settings::write_json(&product_path(state, project)?, &product)?;
    }
    // A shared sprint worktree stays for the sprint's own merge and cleanup.
    if context::shared_member(root, project, task)? {
        return Ok(json!({"done":true,"noFileChanges":true,"worktreeCleanup":"shared"}));
    }
    use cortex_core::{
        workspace::worktrees::{self, Cleanup},
        OpenMode,
    };
    let cleanup = (|| {
        let store = context::open(root, OpenMode::RuntimeValidate)?
            .ok_or_else(|| context::core(cortex_core::CoreError::Refused("worktree_not_owned")))?;
        store
            .write(|db| worktrees::queue_merge_cleanup_tx(db, project, task))
            .map_err(context::core)?;
        worktrees::finish_cleanup(&store, project, task, Cleanup::Close).map_err(context::core)
    })();
    let status = match cleanup {
        Ok(Some(v)) => v["status"].clone(),
        _ => json!("retained"),
    };
    Ok(json!({"done":true,"noFileChanges":true,"worktreeCleanup":status}))
}

async fn integrate(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
    git: &mut Git,
    automatic: bool,
) -> Result<Value> {
    if !params.is_object() {
        return Err(malformed());
    }
    if !automatic && params["confirmed"] != true {
        return Err(refuse(
            "confirmation_required",
            "Confirm this Git action first.",
        ));
    }
    // One Git-changing owner action per repository, from admission to the recorded
    // outcome: a second one is refused at once, never interleaved or queued.
    // A background fetch of the repository is waited for (bounded), never a refusal.
    let _repo = Lock::long_after_background(
        state,
        &super::git::repo_lock(root),
        "integration_in_progress",
        REPO_BUSY,
    )
    .await?;
    // Bringing the target into the task branch is its own admission, under the same
    // repository lock; it never touches the target.
    if !automatic && params["method"] == "update" {
        return update::run(root, project, state, params, git).await;
    }
    // Integrate reads the saved overlay, not the enriched product projection. The
    // checks below run without the machine lock; the record they read is checked
    // again under it before the durable intent.
    let saved = super::native::product(state, project)?;
    let tasks = saved["tasks"].as_object().ok_or_else(malformed)?;
    let record = match params["taskId"].as_str() {
        Some(task) => tasks.get(task).unwrap_or(&Value::Null),
        None if params["taskId"].is_null() => &Value::Null,
        None => return Err(malformed()),
    };
    if params.get("queuedSquashRef").is_some()
        || (!automatic
            && params["method"] == "squash"
            && params["requestId"].is_string()
            && params["taskId"].is_string())
    {
        if let Some(reply) = beside::resume(root, state, project, record, params)? {
            return super::integration_squash::replay(reply);
        }
    }
    if params.get("queuedSquashRef").is_none() && beside::waiting(record).is_some() {
        return Err(refuse(
            "integration_in_progress",
            "Cancel the queued merge before choosing a different integration.",
        ));
    }
    if params.get("finishConfirmation").is_some()
        || (params.get("queuedSquashRef").is_some() && finish_update::accepted(record))
    {
        finish_update::validate_squash(record, params)?;
    }
    let scheduler_sprint = &params["sprintId"];
    let recheck = &params["expectedHold"];
    let automatic_params;
    let mut in_place_only = false;
    let params = if automatic {
        let task = params["taskId"].as_str().ok_or_else(malformed)?;
        if !scheduler_sprint.is_string()
            || !automatic_member(&saved, task, scheduler_sprint, recheck)
        {
            return Ok(json!({"deferred":true}));
        }
        let accepted = &record["acceptance"];
        let consent = &accepted["finishConsent"];
        let finish_consent_target = super::task_review::finish_branch(&consent["targetBranch"]);
        in_place_only = consent["sprintId"] == *scheduler_sprint
            && record["checkout"]["kind"] == "main"
            && consent.get("targetBranch").is_some_and(Value::is_null);
        let finish_consent_matches = consent["sprintId"] == *scheduler_sprint
            && record["checkout"]["kind"] == "main"
            && (if in_place_only {
                crate::native_effects::no_repository(root).await
            } else {
                finish_consent_target.is_some_and(|target| {
                    finish_target_unchanged(&saved, record, scheduler_sprint, target)
                })
            });
        if record["status"] == "ready_to_merge"
            && accepted.is_object()
            && accepted["automatic"] != true
            && !finish_consent_matches
            && record["acceptedRevision"].is_string()
        {
            return Ok(json!({"ownerIntegration":true,"code":"owner_accepted",
                "reason":"You accepted this result. Open the task to confirm how to finish it."}));
        }
        if (accepted["automatic"] != true && !finish_consent_matches)
            || !record["acceptedRevision"].is_string()
        {
            return Err(refuse(
                "automatic_acceptance_required",
                "There is no current automatic acceptance of verified work.",
            ));
        }
        let identity = super::files::revision(
            json!([task, accepted["version"], accepted["digest"]])
                .to_string()
                .as_bytes(),
        );
        let mut request = json!({"taskId":task,"method":"commit","digest":accepted["digest"],
            "message":"Finish verified Workspace task","requestId":format!("automatic-finish-{identity}")});
        if finish_consent_matches && !in_place_only {
            request["targetBranch"] = consent["targetBranch"].clone();
        }
        automatic_params = request;
        &automatic_params
    } else {
        params
    };
    if !truth(record) {
        return Err(stale());
    }
    if !record.is_object() {
        return Err(malformed());
    }
    if record["status"] != "ready_to_merge" || !truth(&record["acceptance"]) {
        return Err(stale());
    }
    if !record["acceptance"].is_object()
        || !(params["digest"].is_null() || params["digest"].is_string())
        || !(record["acceptance"]["digest"].is_null() || record["acceptance"]["digest"].is_string())
    {
        return Err(malformed());
    }
    if record["acceptance"]["digest"] != params["digest"] {
        return Err(stale());
    }
    let task = params["taskId"].as_str().ok_or_else(malformed)?;
    let settled_peers = verify_parallel_finish(root, project, task, &saved).await?;
    // Unsupported legacy shapes retain their interpreter before inspection.
    let binding = context::owned_checkout(root, project, task)?;
    let mut inspected = record.clone();
    if let Some(w) = &binding {
        if context::shared_member(root, project, task)? {
            inspected["checkout"]["shared"] = json!(true);
        }
        context::set_worktree(&mut inspected, w);
    }
    if truth(&params["targetBranch"]) {
        inspected["targetBranch"] = params["targetBranch"].clone();
    }
    if truth(&inspected["targetBranch"]) && !inspected["targetBranch"].is_string()
        || truth(&record["baseRevision"]) && !record["baseRevision"].is_string()
        || truth(&record["checkout"]) && !record["checkout"].is_object()
        || record["checkout"].is_object() && !record["checkout"]["kind"].is_string()
    {
        return Err(malformed());
    }
    let facts = task_facts_git::read_for_finish(root, &inspected, task, git).await?;
    // An inspection that did not finish decides nothing: the next pass checks again.
    if automatic && facts["inspectionIncomplete"] == true {
        return Ok(json!({"deferred":true}));
    }
    let contained = !automatic && facts["alreadyInTarget"] == true;
    let already_in_target = || -> Result<Value> {
        Err(refuse(
            "already_in_target",
            format!(
                "Already in {}. Confirm Close task instead; no Git operation is needed.",
                facts["targetBranch"].as_str().ok_or_else(malformed)?
            ),
        ))
    };
    // Preserve existing containment admission for unwitnessed actions. For an
    // accepted ordinary commit, drift must win even if it made the task diff empty.
    let no_file_changes = binding.is_some()
        && facts["noChanges"] == true
        && facts["alreadyInTarget"] == true
        && facts["pendingPaths"]
            .as_array()
            .is_some_and(|p| p.is_empty());
    if contained && !no_file_changes && !record["acceptance"]["committedDigest"].is_string() {
        return already_in_target();
    }
    let shared_external = !settled_peers.is_empty()
        && binding.is_some()
        && context::shared_member(root, project, task)?;
    let external_checkout_id = binding
        .as_ref()
        .filter(|_| shared_external)
        .map(|w| w.id.as_str());
    let external_commit = if automatic
        && record["acceptance"]["automatic"] == true
        && (binding.is_none() && record["checkout"]["kind"] == "main" || shared_external)
    {
        match facts["targetBranch"].as_str() {
            Some(target) => {
                let source = binding
                    .as_ref()
                    .map_or(root, |worktree| worktree.path.as_path());
                git.prove_external_accepted_commit(source, record, target, external_checkout_id)
                    .await
            }
            None => None,
        }
    } else {
        None
    };
    let verification_record = if let Some(observed) = &external_commit {
        // Apply the same result identity mapping as a Workspace Commit.
        // Completion independently rechecks the current checkout and receipts.
        inspected["acceptance"]["committedDigest"] = json!(observed.digest);
        &inspected
    } else {
        record
    };
    let verified = verified_result(
        root,
        project,
        task,
        &params["digest"],
        verification_record,
        "Only a completed runtime result can be accepted.",
        automatic,
    )
    .await?;
    let path = match &binding {
        Some(w) => w.path.clone(),
        None => super::retention::task_path(root, record, git).await?,
    };
    if record["requiresFreshResult"]
        == serde_json::json!({"resultId":verified["resultId"],"version":verified["version"]})
    {
        return Err(refuse("review_required", "The source changed after this result. Run fresh checks and review the new result before integration."));
    }
    if truth(&record["acceptedRevision"])
        && external_commit.is_none()
        && !(binding.is_some() && record["acceptance"]["committedDigest"].is_string())
    {
        let current = super::legacy_source::capture(&path).map_err(context::core)?;
        if current.as_deref() != record["acceptedRevision"].as_str()
            && !own_files_intact_since_acceptance(root, project, task, record, &path)?
        {
            return Err(refuse(
                "workspace_drift",
                own_files_changed_reason(
                    root,
                    project,
                    task,
                    &path,
                    "Files changed after acceptance. Rerun checks and accept the new result.",
                ),
            ));
        }
    }
    if in_place_only {
        // Consent for a folder without Git authorizes only an in-place close.
        // A newly available repository can never turn it into Git consent.
        if binding.is_some() || !crate::native_effects::no_repository(&path).await {
            return Err(refuse(
                "automatic_finish_unavailable",
                "The project folder is no longer confirmed to be without Git. Refresh before approving finish.",
            ));
        }
        return finish_in_place(state, project, task, record, scheduler_sprint, recheck);
    }
    if no_file_changes {
        return finish_no_changes(
            root,
            project,
            state,
            task,
            record,
            scheduler_sprint,
            recheck,
            automatic,
        );
    }
    if automatic
        && record["checkout"]["kind"] == "worktree"
        && !context::shared_member(root, project, task)?
    {
        if separate_worktree_sprint_member(&saved, task, scheduler_sprint) {
            // This branch runs only after the accepted runtime result and its
            // current source have been verified. Keep the task ready for owner
            // integration; never commit into the project's open checkout here.
            return Ok(json!({
                "ownerIntegration": true,
                "code": "separate_worktree_merge",
                "reason": "This task is complete in its own worktree. Review and merge its branch yourself."
            }));
        }
        return Err(refuse(
            "native_worktree_unavailable",
            "Automatic requires the project folder checkout or an admitted separate-worktree sprint.",
        ));
    }
    if contained {
        return already_in_target();
    }
    if !git.is_repo(&path).await? {
        if automatic {
            return finish_in_place(state, project, task, record, scheduler_sprint, recheck);
        }
        return Err(refuse("git_required", "The accepted changes are already in the project folder. Close the task as-is, or initialize Git before using merge or PR operations."));
    }
    // A repository without any commit has no branch to integrate into: like a
    // folder without Git, the accepted result already is the project folder.
    // Retrying a merge could never succeed until the owner makes a first commit.
    if !git.has_history(&path).await? {
        if automatic {
            return finish_in_place(state, project, task, record, scheduler_sprint, recheck);
        }
        return Err(refuse("no_commits", "This repository has no commits yet, so there is no branch to merge into. The accepted changes are already in the project folder: close the task as-is, or make a first commit before using merge or PR operations."));
    }
    let source = git
        .out(&path, &["branch", "--show-current"])
        .await?
        .trim()
        .to_owned();
    let target = facts["targetBranch"]
        .as_str()
        .ok_or_else(malformed)?
        .to_owned();
    let target = target.as_str();
    if target.starts_with('-')
        || !git
            .success(root, &["check-ref-format", "--branch", target])
            .await?
    {
        return Err(refuse("invalid_branch", "Choose a valid target branch."));
    }
    if !git
        .success(
            root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{target}"),
            ],
        )
        .await?
    {
        return Err(refuse(
            "unknown_branch",
            "The target branch must exist locally.",
        ));
    }
    if let Some(base) = inspected["baseRevision"].as_str().filter(|s| !s.is_empty()) {
        if !git
            .success(&path, &["merge-base", "--is-ancestor", base, target])
            .await?
        {
            return Err(refuse("incompatible_target", "This target predates the task base. Choose a descendant branch, or integrate this patch manually."));
        }
    }
    let message = params["message"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| refuse("empty_message", "Write a commit message first."))?;
    if source.is_empty() {
        return Err(refuse(
            "detached_checkout",
            "A task must have a branch before merging.",
        ));
    }
    if !git
        .out(&path, &["diff", "--name-only", "--diff-filter=U"])
        .await?
        .trim()
        .is_empty()
    {
        return Err(refuse(
            "merge_conflict",
            "Resolve the task's conflict first.",
        ));
    }
    if automatic && source != target {
        return Ok(json!({"ownerIntegration":true,"reason":format!(
            "Finishing this task would integrate {source} into {target}. Confirm the merge or pull request."
        )}));
    }
    let method = params["method"].as_str().unwrap_or("");
    // Containment also recognizes historical commits. For Automatic, an empty
    // task-owned diff is a certified no-op even when the checkout contains
    // unrelated owner work. The facts are only produced after the runtime has
    // matched every recorded task path (or proved that the answer requested no
    // changes), so this does not turn unknown work into a successful finish.
    let attributed_landed = automatic && source == target && task_already_landed(&facts);
    let verified_no_effect = automatic
        && external_commit.is_none()
        && source == target
        && !attributed_landed
        && facts["commitAvailable"] != true
        && !facts["repairPaths"].is_array()
        && accepted_without_pending_effects(root, &path, project, task, target, record, git)
            .await?;
    let already_landed = attributed_landed || verified_no_effect || external_commit.is_some();
    if source == target {
        if method != "commit" {
            return Err(refuse("same_branch", format!("This task is already on {target}. Use Commit to this branch, or confirm Close task; there is no branch integration.")));
        }
        if automatic && facts["repairPaths"].is_array() {
            return Ok(
                json!({"done": false, "repairPaths": facts["repairPaths"], "reason": "The recorded task files have changed. Review their current contents and publish a fresh result."}),
            );
        }
        if facts["commitAvailable"] != true && !already_landed {
            return Err(refuse(
                "task_content_unknown",
                facts["reason"]
                    .as_str()
                    .unwrap_or("Refresh the task before committing."),
            ));
        }
    } else if method != "squash" && method != "pr" {
        return Err(refuse(
            "unsupported_action",
            "Choose squash merge or pull request.",
        ));
    }
    // A task's own worktree whose accepted result was never committed (an older
    // acceptance, or one whose commit at acceptance did not happen) is committed here,
    // on confirmation, exactly as accepted; a worktree that changed since is refused.
    let own_worktree = binding.is_some() && !context::shared_member(root, project, task)?;
    let commit_accepted = own_worktree
        && (method == "squash" || method == "pr")
        && git.operation(&path).await?.is_null()
        && !git.clean(&path).await?;
    if commit_accepted {
        let current = super::legacy_source::capture_for_acceptance(&path).ok();
        if record["acceptance"]["committedDigest"].is_string()
            || !record["acceptedRevision"].is_string()
            || current.as_deref() != record["acceptedRevision"].as_str()
        {
            return Err(refuse("workspace_drift", ACCEPTED_DRIFT));
        }
    }
    if method == "pr"
        && !commit_accepted
        && (!git.clean(&path).await? || !git.operation(&path).await?.is_null())
    {
        return Err(refuse("dirty_checkout", "Commit the accepted changes and push the task branch before creating its pull request."));
    }
    if method == "pr" && !super::settings::available("gh") {
        return Err(refuse(
            "gh_unavailable",
            "Install and sign in to GitHub CLI (gh) to create a pull request.",
        ));
    }
    // The owner confirmed a squash of the task's own worktree while its target moved
    // on: the confirmation first brings the target into the task branch (see
    // `effects::apply`); the target itself is never touched before fresh checks.
    let mut update_first = false;
    if binding.is_some() && method == "squash" {
        if params
            .get("deleteWorktree")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(malformed());
        }
        if !commit_accepted && (!git.clean(&path).await? || !git.operation(&path).await?.is_null())
        {
            return Err(refuse(
                "dirty_checkout",
                "Commit the task work first. Squash only changes the target checkout.",
            ));
        }
        if !git
            .success(
                &path,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &format!("refs/heads/{target}"),
                    "HEAD",
                ],
            )
            .await?
        {
            if automatic || !own_worktree {
                return Err(refuse("review_required", "Update the task branch from the target, then run fresh checks and review it before squash."));
            }
            update_first = true;
        }
    }
    let same = |a: &Path, b: &Path| {
        a == b
            || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    };
    let target_tree = git
        .trees(root)
        .await?
        .iter()
        .find(|t| t["branch"] == target)
        .and_then(|t| t["path"].as_str())
        .map(std::path::PathBuf::from);
    let mut beside_writer: Option<beside::Beside> = None;
    if let Some(tree) = target_tree.as_deref().filter(|t| !same(t, &path)) {
        if binding.is_some() && method == "squash" {
            if !git.operation(tree).await?.is_null() {
                return Err(refuse(
                    "operation_in_progress",
                    "Finish or abort the target checkout's Git operation first.",
                ));
            }
            // Another task is writing this checkout: the squash runs beside it when none
            // of its files is one the task holds, and otherwise waits for their release.
            if let Some(holder) = context::checkout_writer(root, project, tree)? {
                let admitted = beside::admit(
                    &beside::Target {
                        root,
                        state,
                        project,
                        task,
                        tree,
                        path: &path,
                        target,
                        source: &source,
                        params,
                        record,
                    },
                    &holder,
                    git,
                )
                .await?;
                match admitted {
                    beside::Admission::Queued(reply) => return Ok(reply),
                    beside::Admission::Beside(found) => beside_writer = Some(found),
                }
            }
        }
        if beside_writer.is_none() && !git.clean(tree).await? {
            return Err(refuse(
                "dirty_target",
                "The target checkout has uncommitted work. Commit or move it yourself first.",
            ));
        }
    }
    // Read-only recheck before the durable intent: helper data in the index, and
    // for a shared branch the exact task-owned paths about to be committed.
    if !already_landed {
        effects::private_index(&path, git).await?;
    }
    let mut pending_paths = Vec::new();
    if method == "commit" && external_commit.is_none() {
        let current = task_facts_git::read_for_finish(root, &inspected, task, git).await?;
        let unchanged = if verified_no_effect {
            !current["repairPaths"].is_array() && current["commitAvailable"] != true
        } else if already_landed {
            task_already_landed(&current)
        } else {
            current["commitAvailable"] == true && current["pendingPaths"] == facts["pendingPaths"]
        };
        if !unchanged {
            return Err(refuse(
                "task_content_unknown",
                "Task files changed. Refresh before committing.",
            ));
        }
        pending_paths = facts["pendingPaths"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
    }
    // The durable intent is committed before Git. Drop/cancellation leaves it
    // dispatched; neither a helper nor a retry may reinterpret that as failure.
    // The machine lock is held only for this admission. Git, hooks and GitHub run
    // after it is released; this task's other owner actions are refused meanwhile.
    let lock = Lock::new(state, "machine.lock")?;
    let mut product = super::native::product(state, project)?;
    let claim = settings::claim(state, project, task, IN_PROGRESS, &lock)?;
    if product["tasks"][task] != *record
        || settled_peers
            .iter()
            .any(|peer| product["tasks"][peer] != saved["tasks"][peer])
    {
        return Err(stale());
    }
    if automatic
        && (!automatic_member(&product, task, scheduler_sprint, recheck)
            || super::task_review::finish_branch(&params["targetBranch"]).is_some_and(|target| {
                !finish_target_unchanged(&product, record, scheduler_sprint, target)
            }))
    {
        return Ok(json!({"deferred":true}));
    }
    let intent = match super::ledger::Intent::begin_locked(
        state,
        if automatic {
            "automatic.finish"
        } else {
            "product.integrate"
        },
        project,
        Some(root),
        params,
        &lock,
    )? {
        super::ledger::Begin::Run(intent) => intent,
        super::ledger::Begin::Replay(reply) => return super::integration_squash::replay(reply),
    };
    drop(lock);
    let plan = effects::Plan {
        root,
        project,
        state,
        task,
        path: &path,
        source: &source,
        target,
        method,
        message,
        params,
        verified: &verified,
        pending_paths,
        target_tree,
        automatic,
        already_landed,
        verified_no_effect,
        external_commit: external_commit.as_ref(),
        external_checkout_id,
        owned_worktree: binding.is_some(),
        commit_accepted,
        update_first,
        beside: beside_writer,
    };
    let outcome = effects::apply(&plan, &mut product, git).await;
    // An overlay failure after Git is ambiguous, not safe to rerun.
    let reply = super::native::envelope(outcome);
    intent.finish(state, &reply)?;
    drop(claim);
    super::integration_squash::replay(reply)
}

#[cfg(test)]
mod tests;

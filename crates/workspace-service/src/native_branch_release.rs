//! Runtime release of a branch held by a Cortex-owned linked checkout.
//!
//! Git cannot check a branch out in the project folder while a linked worktree holds it.
//! When the holder is a checkout the runtime made (this task's copy, or another task's
//! copy that is idle), the runtime detaches that holder at its current commit and records
//! an event. No file changes. Checkouts the runtime does not own are reported and never touched.
use cortex_core::{
    channels::Identity,
    lifecycle,
    store::executor::StoreExecutor,
    workspace::worktrees::release::{self, Outcome},
    CoreError, CoreResult,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) const KIND: &str = "release_branch";

pub(super) fn branch_arg(args: &Value) -> CoreResult<String> {
    let bad = || CoreError::Refused("invalid_arguments");
    let branch = args["rev"].as_str().ok_or_else(bad)?;
    if branch.is_empty()
        || branch.len() > 256
        || branch.starts_with('-')
        || branch.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(bad());
    }
    Ok(branch.to_owned())
}

/// The structured answer for each outcome; `retry` tells the caller what to do next.
pub(super) fn describe(branch: &str, outcome: &Outcome) -> Value {
    match outcome {
        Outcome::Free => json!({"status":"free","branch":branch,
            "next":"No other checkout holds this branch. Run the checkout again; any other refusal is not a held branch."}),
        Outcome::Released(done) => json!({"status":"released","branch":branch,
            "released":done.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            "next":"The runtime detached the Cortex checkout at its current commit; its files are unchanged. Run the checkout again now. Uncommitted and untracked files in the project folder are carried over; a real conflict is reported by Git with the exact files."}),
        Outcome::Waiting { task, path } => json!({"status":"waiting","branch":branch,
            "holder":{"worktree":path,"task":task,"owner":"active_cortex_task"},
            "next":"Another active task is using this checkout. Retry release_branch when that task is idle or finished; the runtime then releases it. It is not blocked for good and needs no owner decision unless the task never settles."}),
        Outcome::Foreign { paths } => json!({"status":"foreign_worktree","branch":branch,
            "holders":paths,
            "next":"A checkout that Cortex did not create holds this branch, so the runtime leaves it alone. Report these paths to the owner; they can free the branch themselves."}),
    }
}

pub(super) async fn execute(
    executor: &Arc<StoreExecutor>,
    credential: &cortex_core::channels::Credential,
    i: &Identity,
    mode: &str,
    root: &Path,
    checkout: Option<&Value>,
    args: &Value,
) -> CoreResult<Value> {
    let branch = branch_arg(args)?;
    let linked = checkout.is_some();
    if i.role != "worker" || crate::native_engine_policy::read_only(i) {
        return Err(CoreError::Refused("worker_required"));
    }
    if linked && mode != "auto" {
        return Err(CoreError::Refused("worktree_command_cwd_refused"));
    }
    let logical: PathBuf = checkout
        .and_then(|c| c["logical"].as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    let mut repo = logical.clone();
    if let Some(sub) = args["path"].as_str() {
        crate::native_project::safe(sub)?;
        repo = repo.join(sub);
    }
    let repo = repo
        .canonicalize()
        .map_err(|_| CoreError::Refused("invalid_cwd"))?;
    if !repo.starts_with(&logical) {
        return Err(CoreError::Refused("invalid_cwd"));
    }
    let (c, expected, b, r) = (credential.clone(), i.clone(), branch.clone(), repo.clone());
    let (value, key) = (args.clone(), args["request_key"].as_str().unwrap_or_default().to_owned());
    let reply = executor
        .write(move |db| {
            let now = cortex_core::channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if now != expected {
                return Err(CoreError::Refused("channel_or_access_changed"));
            }
            crate::native_project::writable(db, &now, None)?;
            let task = now.task.clone();
            let outcome = release::release(&r, &b, &|p| release::classify(db, &task, p))?;
            let mut result = describe(&b, &outcome);
            result["settled"] = json!(true);
            result["complete"] = json!(true);
            result["repository"] = json!(r);
            if let Outcome::Released(done) = &outcome {
                for item in done {
                    let payload = json!({"channel_id":c.channel_id,"request_key":key,
                        "branch":item.branch,"worktree":item.path,"commit":item.commit,
                        "holder_task":item.task,"own_task":item.own,"detached":true,
                        "requested_by":task,"repository":r});
                    lifecycle::event_tx(db, &task, "NATIVE_BRANCH_RELEASED", payload.clone())?;
                    if let Some(holder) = item.task.as_deref().filter(|t| *t != task) {
                        lifecycle::event_tx(db, holder, "NATIVE_BRANCH_RELEASED", payload)?;
                    }
                }
            }
            let digest = crate::native_project::digest(&serde_json::to_vec(&json!(["project_git", value]))?);
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
                (&task, &key, &c.channel_id, "project_git", digest, result.to_string()),
            )?;
            Ok(result)
        })?
        .await
        .map_err(|_| CoreError::Refused("native_host_closed"))??;
    Ok(crate::native_sources::reply(reply))
}

//! A squash into a checkout that another task is still writing. The squash changes only
//! its own files, so it runs now beside the writer when none of them is a file the writer
//! holds or has uncommitted; the writer's own files stay exactly as they are. When some
//! overlap, the owner's confirmation is recorded on the task (`merge.queuedSquash`) and
//! the runtime runs the squash by itself once those files are released (see
//! `native_driver::sprints::queued_squash`).
use crate::machine::{
    context,
    git::Git,
    ledger::{Begin, Intent},
    native::*,
    settings,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

/// The target checkout's state the squash runs beside.
pub(in crate::machine) struct Beside {
    /// The files the squash changes.
    pub files: Vec<String>,
}

pub(in crate::machine) enum Admission {
    Beside(Beside),
    Queued(Value),
}

pub(super) struct Target<'a> {
    pub root: &'a Path,
    pub state: &'a Path,
    pub project: &'a str,
    pub task: &'a str,
    pub tree: &'a Path,
    pub path: &'a Path,
    pub target: &'a str,
    pub source: &'a str,
    pub params: &'a Value,
    pub record: &'a Value,
}

fn names(text: &str) -> Vec<String> {
    text.split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Paths with uncommitted changes in the checkout.
async fn status_paths(tree: &Path, git: &mut Git) -> Result<Vec<String>> {
    let text = git
        .out(
            tree,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
            ],
        )
        .await?;
    let paths = names(&text)
        .into_iter()
        .filter_map(|entry| entry.get(3..).map(str::to_owned))
        .collect();
    Ok(paths)
}

/// Admit a squash of `source` into `tree`, which `holder` is still using.
pub(super) async fn admit(t: &Target<'_>, holder: &str, git: &mut Git) -> Result<Admission> {
    let range = format!("{}...{}", t.target, t.source);
    let mut files = names(
        &git.out(
            t.path,
            &["diff", "--name-only", "-z", "--no-renames", &range],
        )
        .await?,
    );
    // The accepted result a confirmation still has to commit on the task branch.
    for file in status_paths(t.path, git).await? {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    let dirty_paths = status_paths(t.tree, git).await?;
    let mut held: BTreeSet<String> = context::file_holders(t.root, t.tree, &files)?
        .into_keys()
        .collect();
    held.extend(dirty_paths);
    let overlap: Vec<String> = files
        .iter()
        .filter(|f| held.contains(*f))
        .cloned()
        .collect();
    if overlap.is_empty() {
        return Ok(Admission::Beside(Beside { files }));
    }
    queue(t, holder, &overlap).map(Admission::Queued)
}

/// The sentence the owner reads while the squash waits.
pub(crate) fn waiting_text(target: &str, title: &str, files: usize) -> String {
    format!(
        "Cortex will merge into {target} as soon as «{title}» finishes writing {files} file{}",
        if files == 1 { "" } else { "s" }
    )
}

fn queue(t: &Target<'_>, holder: &str, overlap: &[String]) -> Result<Value> {
    let lock = settings::Lock::new(t.state, "machine.lock")?;
    settings::idle(t.state, t.project, t.task, &lock)?;
    let mut product = crate::machine::native::product(t.state, t.project)?;
    // Cancellation during the overlap checks must not create another confirmation.
    if product["tasks"][t.task] != *t.record {
        return Err(super::stale());
    }
    let title = product["tasks"][holder]["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(holder)
        .to_owned();
    let record = &mut product["tasks"][t.task]["merge"]["queuedSquash"];
    let fresh = record["state"] != "waiting";
    // Consume the owner's delivery key before publishing the queue. The key
    // for the eventual Git dispatch is separate and remains unused while held.
    let owner = if fresh {
        if !t.params["requestId"].is_string() {
            return Err(super::malformed());
        }
        match Intent::begin_locked(
            t.state,
            "product.integrate",
            t.project,
            Some(t.root),
            t.params,
            &lock,
        )? {
            Begin::Run(intent) => Some(intent),
            Begin::Replay(_) => return Err(super::stale()),
        }
    } else {
        None
    };
    let reference = if fresh {
        format!("qs-{}", settings::unique())
    } else {
        record["ref"].as_str().unwrap_or_default().to_owned()
    };
    let text = waiting_text(t.target, &title, overlap.len());
    *record = json!({"ref":reference,"requestId":reference,"state":"waiting","holder":holder,"holderTitle":title,
        "files":overlap.len(),"paths":overlap.iter().take(20).collect::<Vec<_>>(),
        "targetBranch":t.target,"message":t.params["message"],
        "deleteWorktree":t.params["deleteWorktree"] != false,"digest":t.params["digest"],
        "text":text});
    if let Some(reference) = t.params.get("finishConfirmation") {
        record["finishConfirmation"] = reference.clone();
        record["finishCycle"] = t.record["merge"]["finishUpdate"]["confirmation"]["cycle"].clone();
    }
    settings::write_json(&product_path(t.state, t.project)?, &product)?;
    if let Some(owner) = owner {
        owner.finish_locked(
            &json!({"ok":true,"result":{"queued":true,"queuedSquashRef":reference}}),
            &lock,
        )?;
        super::finish_update::record_decision(
            t.root,
            t.project,
            t.task,
            json!({"decision":"squash_queued","ref":reference,"holder":holder,
                "files":overlap.len(),"targetBranch":t.target}),
        );
    }
    Ok(queued_reply(
        &product["tasks"][t.task]["merge"]["queuedSquash"],
    ))
}

fn queued_reply(queued: &Value) -> Value {
    json!({"done":false,"queued":true,"holder":queued["holder"],"holderTitle":queued["holderTitle"],
        "files":queued["files"],"reason":queued["text"]})
}

/// The queued squash of a task that still waits, if any.
pub(crate) fn waiting(record: &Value) -> Option<&Value> {
    let queued = &record["merge"]["queuedSquash"];
    (queued["state"] == "waiting" && queued["ref"].is_string()).then_some(queued)
}

/// One confirmed squash has one ledger identity, however many times its files
/// are checked. A wait never consumes this dispatch key.
pub(crate) fn request(task: &str, queued: &Value) -> Value {
    let mut params = json!({"taskId":task,"method":"squash","confirmed":true,
        "digest":queued["digest"],"targetBranch":queued["targetBranch"],
        "message":queued["message"],"deleteWorktree":queued["deleteWorktree"],
        "queuedSquashRef":queued["ref"],"requestId":queued["requestId"]});
    if let Some(reference) = queued.get("finishConfirmation") {
        params["finishConfirmation"] = reference.clone();
    }
    params
}

fn recorded(
    root: &Path,
    state: &Path,
    project: &str,
    task: &str,
    queued: &Value,
    lock: &settings::Lock,
) -> Result<Option<Value>> {
    if queued["requestId"] != queued["ref"] {
        // Older queues used a different, unrecorded key on each pass.
        return Err(refuse(
            "outcome_unknown",
            "Check Git history before continuing.",
        ));
    }
    Intent::existing_locked(
        state,
        "product.integrate",
        project,
        Some(root),
        &request(task, queued),
        lock,
    )
}

/// Reconcile before inspecting Git, which may have changed during a previous
/// dispatch. The same record is compared again when queueing or claiming.
pub(super) fn resume(
    root: &Path,
    state: &Path,
    project: &str,
    record: &Value,
    params: &Value,
) -> Result<Option<Value>> {
    let task = params["taskId"].as_str().ok_or_else(super::malformed)?;
    let lock = settings::Lock::new(state, "machine.lock")?;
    if params.get("queuedSquashRef").is_none() {
        let Some(reply) = Intent::existing_locked(
            state,
            "product.integrate",
            project,
            Some(root),
            params,
            &lock,
        )?
        else {
            return Ok(None);
        };
        if reply["result"]["queued"] != true {
            // A completed, nonqueued update may have withdrawn acceptance.
            // Leave its normal result checks ahead of replay at Git admission.
            // An unresolved dispatch must stop before any checkout inspection.
            return Ok((reply["code"] == "outcome_unknown").then_some(reply));
        }
        // A redelivered owner command may report its own still-waiting
        // confirmation. It can never create a second one or run Git.
        let saved = crate::machine::native::product(state, project)?;
        let queued = waiting(&saved["tasks"][task])
            .filter(|q| q["ref"] == reply["result"]["queuedSquashRef"])
            .ok_or_else(super::stale)?;
        if let Some(prior) = recorded(root, state, project, task, queued, &lock)? {
            return Ok(Some(prior));
        }
        return Ok(Some(envelope(Ok(queued_reply(queued)))));
    }
    let saved = crate::machine::native::product(state, project)?;
    let queued = waiting(&saved["tasks"][task]).ok_or_else(super::stale)?;
    if saved["tasks"][task] != *record
        || !record["archive"].is_null()
        || !record["archiveHold"].is_null()
        || record["purged"] == true
        || *params != request(task, queued)
    {
        return Err(super::stale());
    }
    recorded(root, state, project, task, queued, &lock)
}

fn unconfirmed(reason: &str) -> bool {
    reason.ends_with("_unknown")
        || reason.ends_with("_unconfirmed")
        || reason.ends_with("_timeout")
        || matches!(
            reason,
            "unknown_outcome"
                | "index_restore_failed"
                | "machine_tool_failed"
                | "machine_tool_cancelled"
                | "machine_refused"
                | "squash_not_completed"
        )
}

/// Older queues were also marked released when dispatch could not be confirmed.
pub(in crate::machine) fn unresolved(queued: &Value) -> bool {
    !queued.is_null()
        && !(queued["state"] == "used"
            || queued["state"] == "released" && !queued["reason"].as_str().is_some_and(unconfirmed))
}

/// A queue record by itself carries no active merge after release or success.
/// Keep all other merge metadata and unresolved outcomes under the usual guards.
pub(in crate::machine) fn history_only(record: &Value) -> bool {
    let merge = &record["merge"];
    merge.as_object().is_some_and(|fields| fields.len() == 1)
        && !merge["queuedSquash"].is_null()
        && !unresolved(&merge["queuedSquash"])
        && (record["conflict"].is_null() || record["conflict"] == "none")
}

/// Release a runtime refusal, or withdraw an undispatched confirmation when
/// the owner cancels (`failure` is absent).
pub(crate) fn release(
    root: &Path,
    state: &Path,
    project: &str,
    task: &str,
    reference: &str,
    failure: Option<&str>,
) -> Result<bool> {
    let reason = failure.unwrap_or("You cancelled the queued merge");
    let released = {
        let lock = settings::Lock::new(state, "machine.lock")?;
        settings::idle(state, project, task, &lock)?;
        let mut product = crate::machine::native::product(state, project)?;
        let queued = &mut product["tasks"][task]["merge"]["queuedSquash"];
        if queued["ref"] != reference || queued["state"] != "waiting" {
            false
        } else {
            let prior = recorded(root, state, project, task, queued, &lock);
            if failure.is_none() && !matches!(prior, Ok(None)) {
                return Err(refuse(
                    "outcome_unknown",
                    "The merge may already have started. Check Git history before continuing.",
                ));
            }
            let uncertain = match prior {
                Err(_) => true,
                Ok(Some(reply)) => reply["code"] == "outcome_unknown" || reply["ok"] != false,
                Ok(None) => false,
            } || unconfirmed(reason);
            queued["state"] = json!(if uncertain { "unknown" } else { "released" });
            queued["reason"] = json!(reason);
            // Cancelling or refusing this queue must not let recovery pick up
            // the same runtime acceptance and start another squash.
            if let Some(reference) = queued["finishConfirmation"].as_str().map(str::to_owned) {
                let cycle = queued["finishCycle"].clone();
                let parent = &mut product["tasks"][task]["merge"]["finishUpdate"]["confirmation"];
                if parent["state"] == "armed"
                    && parent["ref"] == reference
                    && parent["cycle"] == cycle
                {
                    parent["state"] = json!("released");
                    parent["reason"] = json!(reason);
                }
            }
            settings::write_json(&product_path(state, project)?, &product)?;
            true
        }
    };
    if released {
        super::finish_update::record_decision(
            root,
            project,
            task,
            json!({"decision":"squash_released","ref":reference,"reason":reason}),
        );
    }
    Ok(released)
}

/// The owner withdraws the queued squash of a task: nothing merges by itself afterwards and the task is
/// back in Ready to merge with its merge entry points.
pub(in crate::machine) fn cancel(
    root: &Path,
    project: &str,
    state: &Path,
    params: &Value,
) -> Result<Value> {
    let task = params["taskId"].as_str().ok_or_else(super::malformed)?;
    let reference = params["queuedSquashRef"]
        .as_str()
        .ok_or_else(super::malformed)?;
    if !params["requestId"].is_string() {
        return Err(super::malformed());
    }
    let intent = match Intent::begin(state, "product.integrate", project, Some(root), params)? {
        Begin::Run(intent) => intent,
        Begin::Replay(reply) => return crate::machine::integration_squash::replay(reply),
    };
    let reply = envelope(match release(root, state, project, task, reference, None) {
        Ok(true) => Ok(json!({"done":true,"released":true})),
        Ok(false) => Err(super::stale()),
        Err(error) => Err(error),
    });
    intent.finish(state, &reply)?;
    crate::machine::integration_squash::replay(reply)
}

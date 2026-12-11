//! A squash into a checkout that another task is still writing. The squash changes only
//! its own files, so it runs now beside the writer when none of them is a file the writer
//! holds or has uncommitted; the writer's own files stay exactly as they are. When some
//! overlap, the owner's confirmation is recorded on the task (`merge.queuedSquash`) and
//! the runtime runs the squash by itself once those files are released (see
//! `native_driver::sprints::queued_squash`).
use crate::machine::{context, git::Git, native::*, settings};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

/// The target checkout's state the squash runs beside.
pub(in crate::machine) struct Beside {
    /// The files the squash changes.
    pub files: Vec<String>,
    /// The checkout's `git status` before the squash; it must read the same after.
    pub dirty: String,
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
}

fn names(text: &str) -> Vec<String> {
    text.split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The status of a checkout, and the paths it lists.
pub(super) async fn status(tree: &Path, git: &mut Git) -> Result<(String, Vec<String>)> {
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
    Ok((text, paths))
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
    for file in status(t.path, git).await?.1 {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    let (text, dirty) = status(t.tree, git).await?;
    let mut held: BTreeSet<String> = context::file_holders(t.root, t.tree, &files)?
        .into_keys()
        .collect();
    held.extend(dirty.into_iter());
    let overlap: Vec<String> = files.iter().filter(|f| held.contains(*f)).cloned().collect();
    if overlap.is_empty() {
        return Ok(Admission::Beside(Beside { files, dirty: text }));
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
    let _lock = settings::Lock::new(t.state, "machine.lock")?;
    let mut product = crate::machine::native::product(t.state, t.project)?;
    let title = product["tasks"][holder]["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(holder)
        .to_owned();
    let record = &mut product["tasks"][t.task]["merge"]["queuedSquash"];
    let fresh = record["state"] != "waiting";
    let reference = if fresh {
        format!("qs-{}", settings::unique())
    } else {
        record["ref"].as_str().unwrap_or_default().to_owned()
    };
    let text = waiting_text(t.target, &title, overlap.len());
    *record = json!({"ref":reference,"state":"waiting","holder":holder,"holderTitle":title,
        "files":overlap.len(),"paths":overlap.iter().take(20).collect::<Vec<_>>(),
        "targetBranch":t.target,"message":t.params["message"],
        "deleteWorktree":t.params["deleteWorktree"],"digest":t.params["digest"],
        "text":text});
    settings::write_json(&product_path(t.state, t.project)?, &product)?;
    if fresh {
        super::finish_update::record_decision(
            t.root,
            t.project,
            t.task,
            json!({"decision":"squash_queued","ref":reference,"holder":holder,
                "files":overlap.len(),"targetBranch":t.target}),
        );
    }
    Ok(json!({"done":false,"queued":true,"holder":holder,"holderTitle":title,
        "files":overlap.len(),"reason":text}))
}

/// The queued squash of a task that still waits, if any.
pub(crate) fn waiting(record: &Value) -> Option<&Value> {
    let queued = &record["merge"]["queuedSquash"];
    (queued["state"] == "waiting" && queued["ref"].is_string()).then_some(queued)
}

/// Release the queued squash `reference` (the runtime could not run it), recording why.
pub(crate) fn release(
    root: &Path,
    state: &Path,
    project: &str,
    task: &str,
    reference: &str,
    reason: &str,
) -> Result<bool> {
    let released = {
        let _lock = settings::Lock::new(state, "machine.lock")?;
        let mut product = crate::machine::native::product(state, project)?;
        let queued = &mut product["tasks"][task]["merge"]["queuedSquash"];
        if queued["ref"] != reference || queued["state"] != "waiting" {
            false
        } else {
            queued["state"] = json!("released");
            queued["reason"] = json!(reason);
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
    let task = params["taskId"].as_str().unwrap_or_default();
    let reference = {
        let product = crate::machine::native::product(state, project)?;
        waiting(&product["tasks"][task])
            .and_then(|q| q["ref"].as_str().map(str::to_owned))
    };
    let released = match reference {
        Some(reference) => release(
            root,
            state,
            project,
            task,
            &reference,
            "You cancelled the queued merge",
        )?,
        None => false,
    };
    Ok(json!({"done":released,"released":released}))
}

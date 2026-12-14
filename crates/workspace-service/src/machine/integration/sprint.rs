//! The one merge of a shared sprint worktree's branch into the sprint's target branch,
//! once every member has finished onto the sprint branch, and the cleanup of that
//! worktree afterwards. Members commit only their own files onto the sprint branch
//! through the ordinary same-branch commit; nothing here commits task files.
use super::{
    super::{
        context,
        git::Git,
        integration_squash::{self, IndexSnapshot},
        ledger::{Begin, Intent},
        native::*,
        settings::{self, Lock},
        sprint_live,
    },
    REPO_BUSY,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn automatic_authority(sprint: &Value, params: &Value) -> bool {
    super::super::product::automatic_sprint(sprint)
        && sprint["queueState"] == "running"
        && sprint == &params["expected"]
        && params["queueRevision"].is_string()
}

fn changed_branch() -> Refused {
    refuse(
        "workspace_drift",
        "The sprint branch does not match the finished tasks. Inspect the sprint commits before merging.",
    )
}

// A retry may have a different request id (or come from the scheduler). The
// sprint keeps the in-flight effect until a conclusive outcome is published.
fn require_known_merge(sprint: &Value) -> Result<()> {
    if !sprint["mergePending"].is_null() {
        return Err(refuse(
            "outcome_unknown",
            "A sprint merge was dispatched but its outcome was not recorded. Inspect the target branch before continuing.",
        ));
    }
    Ok(())
}

fn record_dispatch(
    state: &std::path::Path,
    project: &str,
    product: &mut Value,
    index: usize,
    pending: Value,
    _lock: &Lock,
) -> Result<()> {
    let sprint = &mut product["sprints"][index];
    require_known_merge(sprint)?;
    sprint["mergePending"] = pending;
    settings::write_json(&product_path(state, project)?, product)
}

// Owner rework commits in the store before the overlay write. Project those
// events even after an interrupted write so an old squash cannot close a new round.
fn product_for_merge(
    root: &std::path::Path,
    state: &std::path::Path,
    project: &str,
    sprint_id: &str,
) -> Result<(Value, usize)> {
    let mut saved = super::super::native::product(state, project)?;
    let index = sprint_live::sprint_index(&saved, project, sprint_id)?;
    if let Some(store) = context::open(root, cortex_core::OpenMode::LiveReadOnly)? {
        let scope = saved["sprints"][index]["taskIds"].to_string();
        super::super::task_rework::project_scoped(
            &store,
            project,
            &mut saved,
            false,
            Some(&scope),
        )?;
    }
    Ok((saved, index))
}

/// Bind the whole series, including earlier results subsequently returned for
/// rework. A clean checkout can have extra commits, or have been reset to an
/// earlier member's tip. Neither is the branch the sprint finished.
async fn verified_head<'a>(
    root: &std::path::Path,
    branch: &str,
    base: &str,
    integrations: impl Iterator<Item = &'a Value>,
    git: &mut Git,
) -> Result<String> {
    let mut recorded = BTreeSet::new();
    for integration in integrations {
        if integration.is_null() {
            continue;
        }
        let head = integration["sourceHead"]
            .as_str()
            .filter(|s| super::super::git::full_commit_id(s))
            .ok_or_else(changed_branch)?;
        if integration["method"] != "commit" || integration["targetBranch"] != branch {
            return Err(changed_branch());
        }
        if head != base {
            recorded.insert(head);
        }
    }
    let source = git
        .out(
            root,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .await?;
    let source = source.trim();
    if !super::super::git::full_commit_id(source)
        || !git
            .success(root, &["merge-base", "--is-ancestor", base, source])
            .await?
    {
        return Err(changed_branch());
    }
    let commits = git
        .out(root, &["rev-list", &format!("{base}..{source}")])
        .await?;
    if commits.lines().collect::<BTreeSet<_>>() != recorded {
        return Err(changed_branch());
    }
    Ok(source.to_owned())
}

/// `automatic`: the queue merges by itself, but only into the branch the project folder
/// has checked out; any other target stays an owner decision (the reply says so).
pub(in crate::machine) async fn run(
    root: &std::path::Path,
    project: &str,
    state: &std::path::Path,
    params: &Value,
    git: &mut Git,
    automatic: bool,
) -> Result<Value> {
    if !automatic && params["confirmed"] != true {
        return Err(refuse(
            "confirmation_required",
            "Confirm this Git action first.",
        ));
    }
    let sprint_id = params["sprintId"]
        .as_str()
        .ok_or_else(|| refuse("invalid_sprint", "Unknown sprint."))?;
    let op = if automatic {
        "automatic.finish"
    } else {
        "product.integrate"
    };
    if params.get("requestId").is_some() {
        let lock = Lock::new(state, "machine.lock")?;
        if let Some(reply) = Intent::existing_locked(state, op, project, Some(root), params, &lock)?
        {
            return integration_squash::replay(reply);
        }
    }
    let _repo = Lock::long_after_background(
        state,
        &super::super::git::repo_lock(root),
        "integration_in_progress",
        REPO_BUSY,
    )
    .await?;
    let (saved, index) = product_for_merge(root, state, project, sprint_id)?;
    let sprint = &saved["sprints"][index];
    if automatic && !automatic_authority(sprint, params) {
        return Ok(json!({"deferred":true}));
    }
    if sprint["checkout"]["kind"] != "worktree" || sprint["checkout"]["shared"] != true {
        return Err(refuse(
            "not_shared_worktree",
            "This sprint does not share one worktree.",
        ));
    }
    require_known_merge(sprint)?;
    if sprint["merge"]["state"] == "merged" {
        let result = json!({"done":true,"merged":true,"alreadyMerged":true});
        // A duplicate acknowledgement also belongs to this round. A late
        // retry must not apply it to a subsequently reopened sprint.
        if params.get("requestId").is_some() {
            let lock = Lock::new(state, "machine.lock")?;
            match Intent::begin_locked(state, op, project, Some(root), params, &lock)? {
                Begin::Replay(reply) => return integration_squash::replay(reply),
                Begin::Run(intent) => {
                    intent.finish_locked(&json!({"ok":true,"result":result}), &lock)?
                }
            }
        }
        return Ok(result);
    }
    if !sprint["archivedAt"].is_null()
        || !(sprint["deleting"].is_null() || sprint["deleting"] == false)
    {
        return Err(refuse("sprint_closed", "This sprint is closed."));
    }
    let landed = sprint["landedMembers"].as_array();
    let members: Vec<&str> = sprint["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|task| !landed.is_some_and(|ids| ids.contains(task)))
        .map(|task| task.as_str().ok_or_else(sprint_live::invalid_members))
        .collect::<Result<_>>()?;
    let live: Vec<&str> = members
        .iter()
        .copied()
        .filter(|t| saved["tasks"][t].is_object() && saved["tasks"][t]["archive"].is_null())
        .collect();
    if live.is_empty() || live.iter().any(|t| saved["tasks"][t]["status"] != "done") {
        return Err(refuse(
            "sprint_not_finished",
            "Finish every task of the sprint before merging its branch.",
        ));
    }
    let mut checkout: Option<cortex_core::workspace::worktrees::Worktree> = None;
    for task in &members {
        if let Some(w) = context::owned_checkout(root, project, task)? {
            if !context::shared_member(root, project, task)?
                || saved["tasks"][task]["sprintId"] != sprint_id
                || checkout.as_ref().is_some_and(|prior| {
                    prior.id != w.id
                        || prior.path != w.path
                        || prior.branch != w.branch
                        || prior.base_sha != w.base_sha
                })
            {
                return Err(changed_branch());
            }
            checkout = Some(w);
        }
    }
    let w = checkout.ok_or_else(|| {
        refuse(
            "worktree_unavailable",
            "The sprint worktree is not available.",
        )
    })?;
    let target = match sprint["targetBranch"].as_str().filter(|s| !s.is_empty()) {
        Some(t) => t.to_owned(),
        None => git.default_branch(root).await?,
    };
    if target.starts_with('-')
        || !git
            .success(root, &["check-ref-format", "--branch", &target])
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
    if target == w.branch {
        return Err(refuse(
            "same_branch",
            "The sprint branch is the target branch.",
        ));
    }
    if w.path.exists() {
        if !git.clean(&w.path).await? || !git.operation(&w.path).await?.is_null() {
            return Err(refuse("dirty_checkout", "The sprint worktree has uncommitted changes or a Git operation in progress. Finish it first."));
        }
    }
    let tree = git
        .trees(root)
        .await?
        .iter()
        .find(|t| t["branch"] == target)
        .and_then(|t| t["path"].as_str())
        .map(std::path::PathBuf::from);
    let Some(tree) = tree else {
        return Err(refuse(
            "target_not_checked_out",
            "Check out the target branch in a folder first; the sprint branch is merged there.",
        ));
    };
    if automatic && tree != root {
        return Ok(json!({"ownerIntegration":true,"reason":format!(
            "Merging the sprint branch into {target} needs your confirmation: it is not the branch open in the project folder.")}));
    }
    context::require_idle_checkout(root, project, &tree)?;
    if !git.clean(&tree).await? || !git.operation(&tree).await?.is_null() {
        return Err(refuse("dirty_target", "The target checkout has uncommitted work or a Git operation in progress. Commit or move it first."));
    }
    let title = sprint["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("sprint");
    let message = params["message"]
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Merge sprint: {title}"));
    let head = verified_head(
        root,
        &w.branch,
        &w.base_sha,
        members
            .iter()
            .map(|task| &saved["tasks"][task]["integration"])
            .chain(sprint["reworkedCommits"].as_array().into_iter().flatten()),
        git,
    )
    .await?;
    let snapshot = prepare_squash(root, &tree, &target, &head, git).await?;
    // Admission races owner edits under machine.lock. Repo and operation claims
    // stay live across Git without making other projects wait for commit hooks.
    let (_claims, intent) = {
        let lock = Lock::new(state, "machine.lock")?;
        let (mut current, index) = product_for_merge(root, state, project, sprint_id)?;
        if current["sprints"][index] != *sprint
            || members
                .iter()
                .any(|id| current["tasks"][id] != saved["tasks"][id])
            || (automatic
                && !sprint_live::matches_queue(
                    root,
                    &current,
                    project,
                    index,
                    string(params, "queueRevision")?,
                )?)
        {
            if automatic {
                return Ok(json!({"deferred":true}));
            }
            return Err(changed_branch());
        }
        let claims = std::iter::once(sprint_id)
            .chain(
                sprint["taskIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .map(|id| settings::claim(state, project, id, REPO_BUSY, &lock))
            .collect::<Result<Vec<_>>>()?;
        let intent = match Intent::begin_locked(state, op, project, Some(root), params, &lock)? {
            Begin::Replay(reply) => return integration_squash::replay(reply),
            Begin::Run(intent) => intent,
        };
        record_dispatch(
            state,
            project,
            &mut current,
            index,
            json!({
                "branch":w.branch,"sourceHead":head,"target":target,"checkoutId":w.id
            }),
            &lock,
        )?;
        (claims, intent)
    };
    let commit = match squash_branch(&tree, &head, &message, snapshot, git).await {
        Ok(commit) => commit,
        Err(error) if matches!(error.code, "integration_conflict" | "integration_failed") => {
            // These refusals prove no commit was made. A subsequent owner
            // request may retry, but the original request retains its reply.
            let lock = Lock::wait(state, "machine.lock")?;
            let (mut product, index) = product_for_merge(root, state, project, sprint_id)?;
            product["sprints"][index]
                .as_object_mut()
                .unwrap()
                .remove("mergePending");
            settings::write_json(&product_path(state, project)?, &product)?;
            let reply = envelope(Err(error));
            intent.finish_locked(&reply, &lock)?;
            return integration_squash::replay(reply);
        }
        Err(error) => return Err(error),
    };
    {
        let lock = Lock::wait(state, "machine.lock")?;
        let (mut product, index) = product_for_merge(root, state, project, sprint_id)?;
        let recorded = &mut product["sprints"][index];
        recorded["merge"] = json!({"state":"merged","target":target,"branch":w.branch,
            "sourceHead":head,"commit":commit,"at":now_ms()});
        if let Some(object) = recorded.as_object_mut() {
            object.remove("mergePending");
            object.remove("landedMembers");
            object.remove("reworkedCommits");
        }
        settings::write_json(&product_path(state, project)?, &product)?;
        drop(lock);
    }
    let cleanup = release(root, project, &members);
    let result = json!({"done":true,"merged":true,"commit":commit,"target":target,"worktreeCleanup":cleanup});
    intent.finish(state, &json!({"ok":true,"result":result}))?;
    Ok(result)
}

/// Releases every member in turn; the last one removes the clean worktree. A retained
/// worktree never undoes the recorded merge.
fn release(root: &std::path::Path, project: &str, members: &[&str]) -> Value {
    use cortex_core::{
        workspace::worktrees::{self, Cleanup},
        OpenMode,
    };
    let mut status = json!("retained");
    for task in members {
        let outcome = (|| {
            let store = context::open(root, OpenMode::RuntimeValidate)?.ok_or_else(|| {
                context::core(cortex_core::CoreError::Refused("worktree_not_owned"))
            })?;
            store
                .write(|db| worktrees::queue_merge_cleanup_tx(db, project, task))
                .map_err(context::core)?;
            worktrees::finish_cleanup(&store, project, task, Cleanup::Close).map_err(context::core)
        })();
        if let Ok(Some(v)) = outcome {
            status = v["status"].clone();
        }
    }
    status
}

/// Read-only checks happen before the durable dispatch boundary.
async fn prepare_squash(
    root: &std::path::Path,
    tree: &std::path::Path,
    target: &str,
    source: &str,
    git: &mut Git,
) -> Result<Option<IndexSnapshot>> {
    let ahead = git
        .out(
            root,
            &[
                "rev-list",
                "--count",
                &format!("refs/heads/{target}..{source}"),
            ],
        )
        .await?;
    if ahead.trim() == "0" {
        return Ok(None);
    }
    IndexSnapshot::capture(tree, git).await.map(Some)
}

async fn squash_branch(
    tree: &std::path::Path,
    source: &str,
    message: &str,
    snapshot: Option<IndexSnapshot>,
    git: &mut Git,
) -> Result<Value> {
    let Some(snapshot) = snapshot else {
        return Ok(Value::Null);
    };
    integration_squash::squash(tree, source, message, snapshot, git).await?;
    Ok(json!(git.out(tree, &["rev-parse", "HEAD"]).await?.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_sprint_merge_requires_the_observed_running_automatic_queue() {
        let expected = json!({"id":"sp","runMode":"automatic","queueState":"running",
            "checkout":{"kind":"worktree","shared":true},"taskIds":["a","b"]});
        let request = json!({"expected":expected,"queueRevision":"revision"});
        assert!(automatic_authority(&expected, &request));
        for (field, value) in [
            ("runMode", json!("manual")),
            ("runMode", json!("hybrid")),
            ("queueState", json!("paused")),
            ("archivedAt", json!(1)),
            ("deleting", json!(true)),
        ] {
            let mut sprint = expected.clone();
            sprint[field] = value;
            assert!(!automatic_authority(&sprint, &request));
            let stale = json!({"expected":sprint,"queueRevision":"revision"});
            assert!(!automatic_authority(&sprint, &stale));
        }
        let mut changed = expected.clone();
        changed["taskIds"] = json!(["a"]);
        assert!(!automatic_authority(&changed, &request));
        assert!(!automatic_authority(
            &expected,
            &json!({"expected":expected})
        ));
    }

    #[tokio::test]
    async fn shared_sprint_merge_rejects_an_extra_commit_or_a_missing_member_head() {
        let root = std::env::temp_dir().join(format!("cw-sprint-head-{}", settings::unique()));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "sprint"]);
        git(&root, &["config", "user.name", "F"]);
        git(&root, &["config", "user.email", "f@example.invalid"]);
        let commit = |name| {
            git(&root, &["commit", "--allow-empty", "-q", "-m", name]);
            git(&root, &["rev-parse", "HEAD"])
        };
        let base = commit("Base");
        let first = commit("First");
        let second = commit("Second");
        let integrations = [first, second.clone()]
            .map(|head| json!({"method":"commit","targetBranch":"sprint","sourceHead":head}));
        let mut g = Git::new();
        assert_eq!(
            verified_head(&root, "sprint", &base, integrations.iter(), &mut g)
                .await
                .unwrap(),
            second
        );
        commit("Extra");
        assert_eq!(
            verified_head(&root, "sprint", &base, integrations.iter(), &mut g)
                .await
                .unwrap_err()
                .code,
            "workspace_drift"
        );
        git(&root, &["checkout", "-q", "-b", "other"]);
        git(&root, &["branch", "-f", "sprint", "HEAD~2"]);
        assert_eq!(
            verified_head(&root, "sprint", &base, integrations.iter(), &mut g)
                .await
                .unwrap_err()
                .code,
            "workspace_drift"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[tokio::test]
    async fn shared_sprint_merge_after_interrupted_publication_never_repeats_git() {
        let base = std::env::temp_dir().join(format!("cw-sprint-replay-{}", settings::unique()));
        let root = base.join("repo");
        let state = base.join("state");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.invalid"]);
        git(&root, &["commit", "--allow-empty", "-qm", "Base"]);
        git(&root, &["checkout", "-qb", "sprint"]);
        std::fs::write(root.join("member"), "Done").unwrap();
        git(&root, &["add", "member"]);
        git(&root, &["commit", "-qm", "Member"]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        git(&root, &["checkout", "-q", "main"]);
        let request =
            json!({"method":"sprint_merge","sprintId":"sp","confirmed":true,"requestId":"first"});
        let mut product = json!({"sprintRunModeVersion":1,"sprints":[{"id":"sp","taskIds":["a"],
            "checkout":{"kind":"worktree","shared":true},"runMode":"automatic","queueState":"running"}]});
        let mut g = Git::new();
        let snapshot = prepare_squash(&root, &root, "main", &head, &mut g)
            .await
            .unwrap();
        let lock = Lock::new(&state, "machine.lock").unwrap();
        let Begin::Run(intent) = Intent::begin_locked(
            &state,
            "product.integrate",
            "p",
            Some(&root),
            &request,
            &lock,
        )
        .unwrap() else {
            panic!("unexpected replay")
        };
        record_dispatch(
            &state,
            "p",
            &mut product,
            0,
            json!({"branch":"sprint","sourceHead":head,
            "target":"main","checkoutId":"one"}),
            &lock,
        )
        .unwrap();
        drop(lock);
        let landed = squash_branch(&root, &head, "Landed", snapshot, &mut g)
            .await
            .unwrap();
        drop(intent); // Simulate process loss before the product or ledger can report success.
        let mut next = request.clone();
        next["requestId"] = json!("next");
        let automatic = json!({"sprintId":"sp","sprintMerge":true,"expected":product["sprints"][0],"queueRevision":"new"});
        for (params, scheduler) in [(&request, false), (&next, false), (&automatic, true)] {
            let err = run(&root, "p", &state, params, &mut g, scheduler)
                .await
                .unwrap_err();
            assert_eq!(err.code, "outcome_unknown");
            assert_eq!(landed, git(&root, &["rev-parse", "HEAD"]));
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn shared_sprint_merge_replays_the_receipt_before_loading_another_round() {
        let state = std::env::temp_dir().join(format!("cw-sprint-receipt-{}", settings::unique()));
        let root = state.join("repo");
        let mut params =
            json!({"method":"sprint_merge","sprintId":"sp","confirmed":true,"requestId":"owner"});
        let Begin::Run(intent) =
            Intent::begin(&state, "product.integrate", "p", Some(&root), &params).unwrap()
        else {
            panic!("unexpected replay")
        };
        let result = json!({"done":true,"merged":true,"commit":"prior"});
        intent
            .finish(&state, &json!({"ok":true,"result":result}))
            .unwrap();
        let mut g = Git::new();
        assert_eq!(
            run(&root, "p", &state, &params, &mut g, false)
                .await
                .unwrap(),
            result
        );
        params["sprintId"] = json!("different");
        assert_eq!(
            run(&root, "p", &state, &params, &mut g, false)
                .await
                .unwrap_err()
                .code,
            "payload_conflict"
        );
        std::fs::remove_dir_all(state).unwrap();
    }

    /// Two members commit their own files onto the sprint branch (the same-branch commit);
    /// the sprint then lands on the target as one commit, and a repeat adds nothing.
    #[tokio::test]
    async fn the_sprint_branch_lands_on_the_target_as_one_commit_and_a_repeat_adds_none() {
        let base = std::env::temp_dir().join(format!("cw-sprint-merge-{}", settings::unique()));
        let root = base.join("repo");
        let tree = base.join("sprint-wt");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "F"),
            ("user.email", "f@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            git(&root, &["config", k, v]);
        }
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Base"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "cw/sprint-abc",
                tree.to_str().unwrap(),
            ],
        );
        for (file, message) in [
            ("first.txt", "First member"),
            ("second.txt", "Second member"),
        ] {
            std::fs::write(tree.join(file), format!("{file}\n")).unwrap();
            git(&tree, &["add", file]);
            git(&tree, &["commit", "-q", "-m", message]);
        }
        let mut g = Git::new();
        let snapshot = prepare_squash(&root, &root, "main", "cw/sprint-abc", &mut g)
            .await
            .unwrap();
        let commit = squash_branch(
            &root,
            "cw/sprint-abc",
            "Merge sprint: demo",
            snapshot,
            &mut g,
        )
        .await
        .unwrap();
        assert_eq!(commit, json!(git(&root, &["rev-parse", "HEAD"])));
        assert_eq!(
            git(&root, &["rev-list", "--count", "main"]),
            "2",
            "base plus one sprint commit"
        );
        assert_eq!(
            git(&root, &["log", "-1", "--format=%s"]),
            "Merge sprint: demo"
        );
        assert_eq!(
            git(&root, &["show", "--name-only", "--format=", "HEAD"])
                .lines()
                .collect::<Vec<_>>(),
            ["first.txt", "second.txt"]
        );
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        // The branch still holds its own two commits; landing it again changes nothing.
        let snapshot = prepare_squash(&root, &root, "main", "cw/sprint-abc", &mut g)
            .await
            .unwrap();
        let again = squash_branch(
            &root,
            "cw/sprint-abc",
            "Merge sprint: demo",
            snapshot,
            &mut g,
        )
        .await
        .unwrap();
        let _ = again;
        assert_eq!(git(&root, &["rev-list", "--count", "main"]), "2");
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        let _ = std::fs::remove_dir_all(base);
    }
}

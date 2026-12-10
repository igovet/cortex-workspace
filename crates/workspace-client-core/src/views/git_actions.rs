//! Git menu and primary action. Produces intents and reasons, not commands.
use super::review::{
    acceptance, behind_target, finish_blocked, in_conflict, integration_facts, result,
};
use crate::{
    model::*,
    store::{
        session_model::{ComposerMode, NOT_CONFIRMED},
        TaskView,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitItemId {
    Commit,
    Fetch,
    Pull,
    Push,
    PullPush,
    Resolve,
    Continue,
    AbortPull,
    Update,
    Merge,
    Pr,
    ViewPr,
    Archive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitItem {
    pub id: GitItemId,
    pub label: String,
    pub icon: &'static str,
    pub why: Option<String>,
    pub sub: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPrimary {
    pub id: Option<GitItemId>,
    pub label: String,
    pub icon: &'static str,
    pub why: Option<String>,
    pub strong: bool,
}
/// Presentation command identifiers understood by the shell's policy gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    GitCommit,
    GitFetch,
    GitPull,
    GitPush,
    GitPullContinue,
    GitPullAbort,
    UpdateFromTarget,
    Integrate,
    OpenPullRequest,
    ArchiveTask,
    EditTask,
    StartTask,
    StopTask,
    RetryTask,
    ContinueTask,
    ConfirmStop,
    ReworkTask,
    CloseTask,
}
pub struct GitContext<'a> {
    pub checkout: Option<&'a RepositoryCheckout>,
    pub repo: Option<&'a ProjectRepository>,
    pub task: Option<&'a TaskView>,
    pub mode: Option<ComposerMode>,
    pub running: Option<GitItemId>,
    pub progress: Option<&'a str>,
    pub gate: &'a dyn Fn(Operation) -> Option<String>,
    pub offered: &'a dyn Fn(Operation) -> bool,
}

pub const RUNNING: &str = "Another Git action from this button is still running.";
pub const LIVE_WRITER: &str = "A task is working in this checkout.";
const NO_UPSTREAM: &str = "No upstream branch";
const NOTHING_TO_PULL: &str =
    "Nothing to pull in the last fetched state. Fetch to check the upstream.";
const NOTHING_TO_PUSH: &str = "Nothing to push";
const NOTHING_TO_COMMIT: &str = "Nothing to commit";
const WORKTREE_UNAVAILABLE: &str =
    "Worktree unavailable. Restore the original checkout and refresh.";
const BOUND_MISSING: &str = "Task worktree unavailable; restore the original checkout and refresh.";
const UNREAD: &str = "Git state not read yet";
const MERGING: &str = "A merge of this task is in progress. Resolve or abort it first.";
pub const DIVERGED: &str =
    "The local and remote histories diverged. Choose Pull… to merge the remote commits, then push.";
pub const PULL_FIRST: &str = "The remote has commits you do not have. Pull first.";
pub const DIRTY: &str = "Commit your uncommitted changes first. A merge over them could not be aborted exactly, and nothing is stashed.";
pub const DETACHED: &str = "This checkout is not on a branch (detached HEAD)";
pub const STOPPED: &str = "A pull is stopped in this checkout. Continue or abort it first.";
pub const ARCHIVE_STOP_UNCONFIRMED: &str = "Process stop was not confirmed.";
pub const PR_UNKNOWN: &str = "GitHub CLI did not report this pull request's address, so it was not recorded. Find it on GitHub.";

pub fn archive_blocked(view: &TaskView) -> Option<String> {
    if view.presentation().archive.is_some() {
        Some("Already in the Archive".into())
    } else {
        view.machine
            .as_ref()
            .filter(|m| m.connection.state != ConnectionState::Connected)
            .map(|m| format!("{} is offline", m.name))
    }
}
pub fn archive_label(view: &TaskView) -> &'static str {
    if view.task.status == Some(TaskStatus::Done) {
        "Archive"
    } else {
        "Archive…"
    }
}

fn remote(repo: Option<&ProjectRepository>) -> bool {
    repo.is_some_and(|r| !r.remote.trim().is_empty())
}
pub fn has_upstream(repo: Option<&ProjectRepository>, c: &RepositoryCheckout) -> bool {
    c.upstream
        .as_ref()
        .map_or_else(|| remote(repo), |s| !s.is_empty())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncCounts {
    pub ahead: u64,
    pub behind: u64,
    pub files: usize,
}
pub fn sync_counts(
    repo: Option<&ProjectRepository>,
    checkout: Option<&RepositoryCheckout>,
) -> Option<SyncCounts> {
    let c = checkout?;
    let up = remote(repo) && has_upstream(repo, c);
    Some(SyncCounts {
        ahead: if up { c.ahead } else { 0 },
        behind: if up { c.behind } else { 0 },
        files: c.files.len(),
    })
}
pub fn tracked_changes(c: &RepositoryCheckout) -> usize {
    c.files
        .iter()
        .filter(|f| f.stage != FileStage::Untracked)
        .count()
}
pub fn stopped_pull<'a>(
    c: Option<&'a RepositoryCheckout>,
    task: Option<&TaskView>,
) -> Option<&'a CheckoutOperation> {
    c?.operation
        .as_ref()
        .filter(|_| !task.is_some_and(in_conflict))
}
pub fn operation_word(op: &CheckoutOperation) -> &'static str {
    if op.kind == "rebase" {
        "rebase"
    } else {
        "merge"
    }
}
pub fn pull_resolving(c: &RepositoryCheckout) -> bool {
    c.pull_resolution
        .as_ref()
        .is_some_and(|r| matches!(r.state.as_str(), "starting" | "resolving"))
}
pub(crate) fn same_branch(v: &TaskView) -> bool {
    !v.target.is_empty()
        && matches!(v.checkout(), Some(Checkout::Main { branch } | Checkout::Worktree { branch, .. }) if branch == &v.target)
}
fn worktree(v: &TaskView) -> bool {
    matches!(v.checkout(), Some(Checkout::Worktree { .. }))
}
fn integration_open(f: &GitContext<'_>, v: &TaskView) -> bool {
    v.has_git != Some(false)
        && v.task.status == Some(TaskStatus::ReadyToMerge)
        && f.mode == Some(ComposerMode::Review)
        && !integration_facts(v).is_some_and(|g| g.already_in_target)
        && (!same_branch(v)
            || integration_facts(v).is_some_and(|g| g.commit_available == Some(true)))
}
fn merge_label(v: &TaskView) -> String {
    if same_branch(v) {
        format!("Commit to {}…", v.target)
    } else if acceptance(v).is_some() {
        "Merge…".into()
    } else {
        "Review and merge…".into()
    }
}
fn not_ready(v: &TaskView, mode: Option<ComposerMode>) -> Option<String> {
    (v.task.status != Some(TaskStatus::ReadyToMerge) || mode != Some(ComposerMode::Review))
        .then(|| "Result not accepted yet".into())
}

pub fn update_blocked(c: Option<&RepositoryCheckout>, v: &TaskView) -> Option<String> {
    if in_conflict(v) {
        Some(MERGING.into())
    } else if c.is_some_and(|c| c.operation.is_some()) {
        Some(STOPPED.into())
    } else if v.process() == Some(ProcessState::Live) {
        Some(format!("{LIVE_WRITER} Stop it first."))
    } else if !matches!(
        v.task.status,
        Some(TaskStatus::Review | TaskStatus::ReadyToMerge)
    ) {
        Some("Available for a finished task".into())
    } else if result(v).is_none() {
        Some("Available once this task has a result".into())
    } else if behind_target(c, &v.target) == Some(0) {
        Some(format!("Up to date with {}", v.target))
    } else if c.is_some_and(|c| tracked_changes(c) > 0) {
        Some(
            "The task's worktree has uncommitted changes. Commit them first; nothing is stashed."
                .into(),
        )
    } else if v.process().is_none()
        || v.presentation().conflict.is_none()
        || v.target.is_empty()
        || c.is_none()
    {
        Some(NOT_CONFIRMED.into())
    } else {
        None
    }
}

pub fn view_pr_item(task: &TaskView, f: &GitContext<'_>) -> Option<GitItem> {
    let integration = task.presentation().integration.as_ref()?;
    if integration.method != IntegrationMethod::Pr || !(f.offered)(Operation::OpenPullRequest) {
        return None;
    }
    let why = if integration.url.as_ref().is_some_and(|url| !url.is_empty()) {
        (f.gate)(Operation::OpenPullRequest)
    } else {
        Some(PR_UNKNOWN.into())
    };
    Some(GitItem {
        id: GitItemId::ViewPr,
        label: "View PR".into(),
        icon: "external",
        why,
        sub: None,
    })
}

pub fn git_items(f: &GitContext<'_>) -> Vec<GitItem> {
    use {GitItemId::*, Operation::*};
    let c = f.checkout;
    let v = f.task;
    let busy = || f.running.map(|_| RUNNING.to_owned());
    let merging = v.filter(|t| in_conflict(t)).map(|_| MERGING);
    let stopped = stopped_pull(c, v);
    let resolving = c
        .filter(|c| pull_resolving(c))
        .map(|_| "Conflict resolution is running. Stop the resolving task first.");
    let held = resolving.or(merging).or(stopped.map(|_| STOPPED));
    let up = c.is_some_and(|c| has_upstream(f.repo, c));
    let remote = remote(f.repo);
    let bound_missing = c.is_none() && v.is_some_and(worktree);
    let unavailable = c.is_some_and(|c| c.unavailable == Some(true));
    let unknown = if unavailable {
        Some(WORKTREE_UNAVAILABLE)
    } else if c.is_some() {
        None
    } else if bound_missing {
        Some(BOUND_MISSING)
    } else {
        Some(UNREAD)
    };
    let diverged = up && c.is_some_and(|c| c.ahead > 0 && c.behind > 0);
    let confirm_pull = diverged || c.is_some_and(|c| c.pull_handoff_available == Some(true));
    let detached = c.filter(|c| c.branch.is_empty()).map(|_| DETACHED);
    let reason = || busy().or_else(|| unknown.or(held).map(str::to_owned));
    let gate = f.gate;
    let mut items = Vec::new();
    let mut add = |id, label: String, icon, why, sub| {
        items.push(GitItem {
            id,
            label,
            icon,
            why,
            sub,
        })
    };
    add(
        Commit,
        "Commit…".into(),
        "commit",
        reason().or_else(|| {
            if c.is_some_and(|c| !c.files.is_empty()) {
                gate(GitCommit)
            } else {
                Some(NOTHING_TO_COMMIT.into())
            }
        }),
        None,
    );
    if remote {
        add(
            Fetch,
            "Fetch".into(),
            "cloud",
            busy().or_else(|| {
                if bound_missing || unavailable {
                    unknown.map(str::to_owned)
                } else {
                    gate(GitFetch)
                }
            }),
            None,
        );
        add(
            Pull,
            if confirm_pull { "Pull…" } else { "Pull" }.into(),
            "download",
            reason().or_else(|| {
                if !up {
                    Some(NO_UPSTREAM.into())
                } else if let Some(why) = detached {
                    Some(why.into())
                } else if c.is_some_and(|c| tracked_changes(c) > 0) {
                    Some(DIRTY.into())
                } else if v.is_some_and(|v| v.process() == Some(ProcessState::Live)) {
                    Some(format!("{LIVE_WRITER} Stop it first."))
                } else {
                    gate(GitPull)
                }
            }),
            None,
        );
        add(
            Push,
            "Push".into(),
            "upload",
            reason().or_else(|| {
                if up && c.is_some_and(|c| c.ahead == 0) {
                    Some(NOTHING_TO_PUSH.into())
                } else if diverged {
                    Some(format!("{PULL_FIRST} {DIVERGED}"))
                } else {
                    gate(GitPush)
                }
            }),
            None,
        );
        add(
            PullPush,
            "Pull and push".into(),
            "refresh",
            reason().or_else(|| {
                if !up {
                    Some(NO_UPSTREAM.into())
                } else if c.is_some_and(|c| c.behind == 0) {
                    Some(NOTHING_TO_PULL.into())
                } else if c.is_some_and(|c| c.ahead == 0) {
                    Some(NOTHING_TO_PUSH.into())
                } else if diverged {
                    Some(DIVERGED.into())
                } else {
                    gate(GitPull).or_else(|| gate(GitPush))
                }
            }),
            None,
        );
    }
    if let Some(op) = stopped {
        let n = op.conflicts.len();
        let plural = if n == 1 { "" } else { "s" };
        let word = operation_word(op);
        add(
            Resolve,
            "Resolve conflicts".into(),
            "alert",
            busy().or_else(|| (n == 0).then(|| "No conflicts left. Continue the pull.".into())),
            (n > 0).then(|| format!("{n} file{plural} in conflict")),
        );
        add(
            Continue,
            format!("Continue {word}"),
            "check",
            busy().or_else(|| resolving.map(str::to_owned)).or_else(|| {
                if n > 0 {
                    Some(format!(
                        "Resolve {n} conflicting file{plural} and mark {} resolved first",
                        if n == 1 { "it" } else { "them" }
                    ))
                } else {
                    gate(GitPullContinue)
                }
            }),
            None,
        );
        add(
            AbortPull,
            format!("Abort {word}…"),
            "x",
            busy()
                .or_else(|| resolving.map(str::to_owned))
                .or_else(|| gate(GitPullAbort)),
            None,
        );
    }
    let Some(v) = v else {
        return items;
    };
    let same = same_branch(v);
    let git = integration_facts(v);
    if !same && worktree(v) && (f.offered)(UpdateFromTarget) {
        add(
            Update,
            format!("Update from {}…", v.target),
            "compare",
            busy()
                .or_else(|| update_blocked(c, v))
                .or_else(|| gate(UpdateFromTarget)),
            None,
        );
    }
    if v.has_git != Some(false) && !git.is_some_and(|g| g.already_in_target) {
        let blocked = || busy().or_else(|| bound_missing.then(|| BOUND_MISSING.into()));
        add(
            Merge,
            if same {
                format!("Commit to {}…", v.target)
            } else {
                "Merge locally…".into()
            },
            "merge",
            blocked().or_else(|| not_ready(v, f.mode)).or_else(|| {
                if same && !git.is_some_and(|g| g.commit_available == Some(true)) {
                    Some(
                        git.and_then(|g| g.reason.clone())
                            .unwrap_or_else(|| "Nothing of this task to commit".into()),
                    )
                } else {
                    finish_blocked(v).or_else(|| gate(Integrate))
                }
            }),
            None,
        );
        if !same && remote {
            add(
                Pr,
                "Create PR…".into(),
                "pr",
                blocked().or_else(|| {
                    if v.presentation()
                        .integration
                        .as_ref()
                        .is_some_and(|i| i.method == IntegrationMethod::Pr)
                    {
                        Some("A pull request is already open for this version".into())
                    } else if v
                        .machine
                        .as_ref()
                        .and_then(|m| m.facts.as_ref()?.gh_available)
                        == Some(false)
                    {
                        Some("GitHub CLI not available".into())
                    } else {
                        not_ready(v, f.mode)
                            .or_else(|| finish_blocked(v))
                            .or_else(|| gate(Integrate))
                    }
                }),
                None,
            );
        }
    }
    if let Some(pr) = view_pr_item(v, f) {
        add(pr.id, pr.label, pr.icon, pr.why, pr.sub);
    }
    add(
        Archive,
        if v.task.status == Some(TaskStatus::Done) {
            "Archive task"
        } else {
            "Archive task…"
        }
        .into(),
        "archive",
        archive_blocked(v).or_else(|| gate(ArchiveTask)),
        None,
    );
    items
}

pub fn git_primary(f: &GitContext<'_>, items: &[GitItem]) -> GitPrimary {
    use GitItemId::*;
    let of = |id| items.iter().find(|i| i.id == id);
    let button = |id, label: String, icon, strong| GitPrimary {
        id: Some(id),
        label,
        icon,
        why: of(id).and_then(|i| i.why.clone()),
        strong,
    };
    let none = |label: &str, icon, why: String| GitPrimary {
        id: None,
        label: label.into(),
        icon,
        why: Some(why),
        strong: false,
    };
    if let Some(id) = f.running {
        let progress = match id {
            Commit => Some("Committing…"),
            Fetch => Some("Fetching…"),
            Pull | PullPush => Some("Pulling…"),
            Push => Some("Pushing…"),
            Continue => Some("Continuing…"),
            AbortPull => Some("Aborting…"),
            Update => Some("Updating…"),
            Merge => Some("Merging…"),
            _ => None,
        };
        let label = f
            .progress
            .or(progress)
            .or_else(|| of(id).map(|i| i.label.as_str()))
            .unwrap_or("Git");
        return GitPrimary {
            id: Some(id),
            label: label.into(),
            icon: "loader",
            why: Some(RUNNING.into()),
            strong: false,
        };
    }
    let c = f.checkout;
    let v = f.task;
    if c.is_some_and(|c| c.unavailable == Some(true)) {
        return none("Worktree unavailable", "alert", WORKTREE_UNAVAILABLE.into());
    }
    if let Some(op) = stopped_pull(c, v) {
        if !op.conflicts.is_empty() {
            return button(Resolve, "Resolve conflicts".into(), "alert", true);
        }
        return button(
            Continue,
            format!("Continue {}", operation_word(op)),
            "check",
            true,
        );
    }
    if let Some(v) = v.filter(|v| integration_open(f, v)) {
        return button(Merge, merge_label(v), "merge", true);
    }
    let Some(c) = c else {
        return none(
            "Git",
            "branch",
            if v.is_some_and(worktree) {
                BOUND_MISSING
            } else {
                UNREAD
            }
            .into(),
        );
    };
    if !c.files.is_empty() {
        return button(Commit, "Commit…".into(), "commit", false);
    }
    let remote = remote(f.repo);
    let up = remote && has_upstream(f.repo, c);
    if up && c.behind > 0 {
        let label = if c.ahead > 0 || c.pull_handoff_available == Some(true) {
            "Pull…"
        } else {
            "Pull"
        };
        return button(Pull, label.into(), "download", false);
    }
    if up && c.ahead > 0 {
        return button(Push, "Push".into(), "upload", false);
    }
    none(
        "Up to date",
        "check",
        if !remote {
            format!("{NOTHING_TO_COMMIT}. This repository is local only.")
        } else if !up {
            format!("{NOTHING_TO_COMMIT}. {NO_UPSTREAM} to compare with.")
        } else {
            "Nothing to commit, pull or push in the last fetched state".into()
        },
    )
}

/// Apply the fixed-order menu by action ID.
pub fn reconcile_items(
    rows: &mut crate::diff::KeyedRows<GitItemId, GitItem>,
    context: &GitContext<'_>,
) -> crate::diff::ChangeSet<GitItemId, GitItem> {
    super::reconcile_rows(rows, git_items(context), |i| i.id)
        .expect("Git menu emits each action at most once")
}

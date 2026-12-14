//! Runtime release of a branch that a Cortex-owned linked checkout holds.
//!
//! Git refuses to check a branch out in the project folder while a linked
//! worktree holds it. When that holder is a checkout the runtime itself made
//! (a task or assignment copy recorded in the store), the runtime detaches the
//! holder at its current commit: `git switch --detach` changes no file, so no
//! work is lost. A marker in the holder's private Git directory records the
//! release, so the checkout stays recognisable and can re-attach later.
//! Checkouts the runtime did not make are reported and never touched.
use super::{checked, git, line, run};
use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const MARKER: &str = "cortex-released-branch";

/// Who a worktree that holds a branch belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// The requesting task's own checkout.
    Own { task: String },
    /// Another task's checkout. `active` means its task is executing now;
    /// `busy` means a supervised command is still open there.
    Cortex {
        task: String,
        active: bool,
        busy: bool,
    },
    /// Not recorded by the runtime.
    Foreign,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released {
    pub path: PathBuf,
    pub branch: String,
    pub commit: String,
    pub task: Option<String>,
    pub own: bool,
}
impl Released {
    pub fn to_json(&self) -> Value {
        json!({"worktree":self.path,"branch":self.branch,"commit":self.commit,
               "task":self.task,"own_task":self.own,"detached":true,"files_changed":false})
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// No other checkout holds the branch.
    Free,
    Released(Vec<Released>),
    /// Another active task holds it with work in progress; nothing was changed.
    Waiting {
        task: String,
        path: PathBuf,
    },
    /// A checkout the runtime does not own holds it; nothing was changed.
    Foreign {
        paths: Vec<PathBuf>,
    },
}

struct Holder {
    path: PathBuf,
    head: String,
}

/// Durable description of the holders observed before a release.  The native
/// service stores this before touching Git; it is also the fence used to
/// reconcile a request whose process died after `switch --detach`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ReservedHolder {
    pub path: PathBuf,
    pub head: String,
    pub task: String,
    pub own: bool,
}

pub fn reservation(
    repo: &Path,
    branch: &str,
    classify: &dyn Fn(&Path) -> Ownership,
) -> CoreResult<(Outcome, Vec<ReservedHolder>)> {
    let held = holders(repo, branch)?;
    if held.is_empty() { return Ok((Outcome::Free, Vec::new())); }
    let mut plan = Vec::new();
    let mut foreign = Vec::new();
    for h in &held {
        match classify(&h.path) {
            Ownership::Foreign => foreign.push(h.path.clone()),
            Ownership::Own { task } => plan.push(ReservedHolder { path: h.path.clone(), head: h.head.clone(), task, own: true }),
            Ownership::Cortex { task, active, busy } => {
                if active && (busy || !clean(&h.path)) {
                    return Ok((Outcome::Waiting { task, path: h.path.clone() }, Vec::new()));
                }
                plan.push(ReservedHolder { path: h.path.clone(), head: h.head.clone(), task, own: false });
            }
        }
    }
    if !foreign.is_empty() { return Ok((Outcome::Foreign { paths: foreign }, Vec::new())); }
    Ok((Outcome::Released(Vec::new()), plan))
}

fn holders(repo: &Path, branch: &str) -> CoreResult<Vec<Holder>> {
    let reference = format!("refs/heads/{branch}");
    checked(git(repo).args(["check-ref-format", &reference]))?;
    let top = line(repo, &["rev-parse", "--show-toplevel"])?;
    let listing = checked(git(repo).args(["worktree", "list", "--porcelain", "-z"]))?;
    let (mut path, mut head, mut found) = (None::<PathBuf>, None::<String>, Vec::new());
    for field in listing.split(|b| *b == 0) {
        if let Some(raw) = field.strip_prefix(b"worktree ") {
            path = Some(PathBuf::from(std::ffi::OsStr::from_bytes(raw)));
            head = None;
        } else if let Some(raw) = field.strip_prefix(b"HEAD ") {
            head = Some(String::from_utf8_lossy(raw).into_owned());
        } else if field == format!("branch {reference}").as_bytes() {
            if let (Some(p), Some(h)) = (path.clone(), head.clone()) {
                if p != Path::new(&top) {
                    found.push(Holder { path: p, head: h });
                }
            }
        }
    }
    Ok(found)
}

fn clean(path: &Path) -> bool {
    run(git(path).args(["status", "--porcelain", "--untracked-files=normal"]))
        .map(|o| o.status.success() && o.stdout.is_empty())
        .unwrap_or(false)
}

fn admin_dir(path: &Path) -> CoreResult<PathBuf> {
    Ok(PathBuf::from(line(
        path,
        &["rev-parse", "--absolute-git-dir"],
    )?))
}

/// Free `branch` in the repository at `repo` for a checkout there. All holders
/// are classified first; nothing is changed unless every one may be released.
pub fn release(
    repo: &Path,
    branch: &str,
    classify: &dyn Fn(&Path) -> Ownership,
) -> CoreResult<Outcome> {
    let (early, expected) = reservation(repo, branch, classify)?;
    if !matches!(early, Outcome::Released(_)) { return Ok(early); }
    release_reserved(repo, branch, &expected, classify)
}

/// Apply a previously committed reservation.  Already detached entries are
/// accepted only when marker, symbolic branch, owner and HEAD all match the
/// reservation; this makes retry after a crash idempotent without releasing a
/// different checkout.
pub fn release_reserved(
    repo: &Path,
    branch: &str,
    expected: &[ReservedHolder],
    classify: &dyn Fn(&Path) -> Ownership,
) -> CoreResult<Outcome> {
    let mut plan = Vec::new();
    let mut done = Vec::new();
    for item in expected {
        let current = holders(repo, branch)?.into_iter().find(|h| h.path == item.path);
        if let Some(h) = current {
            if h.head != item.head { return refuse("worktree_head_changed"); }
            let owner = classify(&h.path);
            let valid = match owner { Ownership::Own { ref task } | Ownership::Cortex { ref task, .. } => task == &item.task, Ownership::Foreign => false };
            if !valid { return refuse("worktree_owner_changed"); }
            plan.push((h, Some(item.task.clone()), item.own));
        } else if detached_by_release(&item.path, branch)
            && line(&item.path, &["rev-parse", "--verify", "HEAD^{commit}"]).ok().as_deref() == Some(item.head.as_str())
            && match classify(&item.path) {
                Ownership::Own { ref task } => item.own && task == &item.task,
                Ownership::Cortex { ref task, .. } => !item.own && task == &item.task,
                Ownership::Foreign => false,
            }
        {
            // The exact request already completed its Git mutation.
            done.push(Released { path: item.path.clone(), branch: branch.to_owned(), commit: item.head.clone(), task: Some(item.task.clone()), own: item.own });
            continue;
        } else { return refuse("release_reconciliation_required"); }
    }
    for (h, task, own) in plan {
        // Re-read inside the step: a holder that moved since the listing is not detached.
        let tip = line(&h.path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        if tip != h.head {
            return refuse("worktree_head_changed");
        }
        let marker = admin_dir(&h.path)?.join(MARKER);
        fs::write(&marker, format!("{branch} {tip}\n"))
            .map_err(|_| CoreError::Refused("worktree_release_failed"))?;
        if checked(git(&h.path).args(["switch", "--detach", "--quiet"])).is_err()
            || line(&h.path, &["rev-parse", "--verify", "HEAD^{commit}"])
                .ok()
                .as_deref()
                != Some(tip.as_str())
        {
            let _ = fs::remove_file(&marker);
            return refuse("worktree_release_failed");
        }
        done.push(Released {
            path: h.path.clone(),
            branch: branch.to_owned(),
            commit: tip,
            task,
            own,
        });
    }
    Ok(Outcome::Released(done))
}

fn read_marker(worktree: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(admin_dir(worktree).ok()?.join(MARKER)).ok()?;
    let (branch, sha) = text.trim().split_once(' ')?;
    Some((branch.to_owned(), sha.to_owned()))
}

/// True when `worktree` is detached by a runtime release of exactly `branch`
/// and has not moved from the released commit.
pub fn detached_by_release(worktree: &Path, branch: &str) -> bool {
    match read_marker(worktree) {
        Some((b, sha)) => {
            b == branch
                && line(worktree, &["symbolic-ref", "--quiet", "HEAD"]).is_err()
                && line(worktree, &["rev-parse", "--verify", "HEAD^{commit}"]).ok() == Some(sha)
        }
        None => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reattach {
    NotReleased,
    Attached,
    /// Stays detached; the code says why (`branch_occupied`, `diverged`, `switch_refused`).
    Kept(&'static str),
}

/// Put a released checkout back on its branch when the branch is free and still
/// ahead of (or at) the released commit. Otherwise it stays detached.
pub fn reattach(worktree: &Path, repo: &Path) -> Reattach {
    let Some((branch, sha)) = read_marker(worktree) else {
        return Reattach::NotReleased;
    };
    if line(worktree, &["symbolic-ref", "--quiet", "HEAD"]).is_ok() {
        // Someone attached it already; the marker is stale.
        let _ = admin_dir(worktree).map(|d| fs::remove_file(d.join(MARKER)));
        return Reattach::NotReleased;
    }
    let reference = format!("refs/heads/{branch}");
    if holders(repo, &branch)
        .map(|h| !h.is_empty())
        .unwrap_or(true)
        || line(repo, &["rev-parse", "--show-toplevel"])
            .ok()
            .and_then(|top| {
                line(repo, &["symbolic-ref", "--quiet", "HEAD"])
                    .ok()
                    .filter(|h| *h == reference)
                    .map(|_| top)
            })
            .is_some()
    {
        return Reattach::Kept("branch_occupied");
    }
    let Ok(head) = line(worktree, &["rev-parse", "--verify", "HEAD^{commit}"]) else {
        return Reattach::Kept("switch_refused");
    };
    let compatible = head == sha
        && run(git(worktree).args(["merge-base", "--is-ancestor", &head, &reference]))
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !compatible {
        return Reattach::Kept("diverged");
    }
    if checked(git(worktree).args(["switch", "--quiet", &branch])).is_err() {
        return Reattach::Kept("switch_refused");
    }
    let _ = admin_dir(worktree).map(|d| fs::remove_file(d.join(MARKER)));
    Reattach::Attached
}

/// Classify a worktree path from recorded runtime state.
pub fn classify(db: &Connection, requester: &str, path: &Path) -> Ownership {
    let p = path.to_string_lossy().into_owned();
    let owner: Option<String> = db
        .query_row(
            "SELECT task_id FROM task_workspaces WHERE workspace_root=?1
             UNION ALL SELECT task_id FROM assignment_worktrees WHERE json_extract(plan_json,'$.path')=?1
             UNION ALL SELECT runtime_task_id FROM native_worktree_starts
               WHERE state='bound' AND json_extract(plan_json,'$.path')=?1 AND runtime_task_id IS NOT NULL
             ORDER BY 1 LIMIT 1",
            [&p],
            |r| r.get(0),
        )
        .ok();
    let Some(task) = owner else {
        return Ownership::Foreign;
    };
    if task == requester {
        return Ownership::Own { task };
    }
    let state: String = db
        .query_row(
            "SELECT state FROM runtime_tasks WHERE task_id=?",
            [&task],
            |r| r.get(0),
        )
        .unwrap_or_default();
    let active = matches!(
        state.as_str(),
        "PLANNING" | "EXECUTING" | "REVIEWING" | "VERIFYING" | "RECONCILING" | "RECOVERING"
    );
    let busy = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_open_commands WHERE task_id=?)",
            [&task],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(true);
    Ownership::Cortex { task, active, busy }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Fixture {
        base: PathBuf,
        repo: PathBuf,
        wt: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }
    fn fixture() -> Fixture {
        let scratch = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let base = scratch.join(format!("cortex-release-{}", uuid::Uuid::new_v4().simple()));
        let repo = base.join("repo");
        let wt = base.join("wt");
        fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a"), "1").unwrap();
        sh(&repo, &["add", "a"]);
        sh(&repo, &["commit", "-q", "-m", "one"]);
        sh(&repo, &["branch", "stage"]);
        sh(
            &repo,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "stage"],
        );
        Fixture { base, repo, wt }
    }
    fn branch_of(p: &Path) -> Option<String> {
        line(p, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok()
    }

    #[test]
    fn own_worktree_is_detached_then_root_switches_keeping_untracked_files() {
        let f = fixture();
        fs::write(f.wt.join("work.txt"), "unsaved").unwrap();
        fs::write(f.repo.join("mount-data.zip"), "zip").unwrap();
        let tip = line(&f.wt, &["rev-parse", "HEAD"]).unwrap();
        let wt = f.wt.clone();
        let out = release(&f.repo, "stage", &|p| {
            assert_eq!(p, wt);
            Ownership::Own { task: "t1".into() }
        })
        .unwrap();
        let Outcome::Released(done) = out else {
            panic!("{out:?}")
        };
        assert_eq!(done[0].commit, tip);
        assert!(done[0].own);
        assert_eq!(branch_of(&f.wt), None);
        assert_eq!(
            fs::read_to_string(f.wt.join("work.txt")).unwrap(),
            "unsaved"
        );
        sh(&f.repo, &["switch", "-q", "stage"]);
        assert_eq!(branch_of(&f.repo).as_deref(), Some("stage"));
        assert_eq!(
            fs::read_to_string(f.repo.join("mount-data.zip")).unwrap(),
            "zip"
        );
        // The branch is now taken, so the released copy stays detached and says why.
        assert!(detached_by_release(&f.wt, "stage"));
        assert_eq!(reattach(&f.wt, &f.repo), Reattach::Kept("branch_occupied"));
        sh(&f.repo, &["switch", "-q", "main"]);
        assert_eq!(reattach(&f.wt, &f.repo), Reattach::Attached);
        assert_eq!(branch_of(&f.wt).as_deref(), Some("stage"));
        assert_eq!(reattach(&f.wt, &f.repo), Reattach::NotReleased);
    }

    #[test]
    fn retry_after_detach_reconciles_without_a_second_git_mutation() {
        let f = fixture();
        let own = |p: &Path| {
            assert_eq!(p, f.wt);
            Ownership::Own { task: "t".into() }
        };
        let (reserved, plan) = reservation(&f.repo, "stage", &own).unwrap();
        assert!(matches!(reserved, Outcome::Released(_)));
        assert_eq!(plan.len(), 1);

        // This is the external mutation that can happen immediately before a
        // process dies, leaving the durable request in its pending state.
        let first = release_reserved(&f.repo, "stage", &plan, &own).unwrap();
        assert!(matches!(first, Outcome::Released(ref items) if items.len() == 1));
        assert!(detached_by_release(&f.wt, "stage"));

        // The same request observes the exact marker/owner/HEAD and reports
        // completion; it does not attempt another switch --detach.
        let retry = release_reserved(&f.repo, "stage", &plan, &own).unwrap();
        assert!(matches!(retry, Outcome::Released(ref items) if items.len() == 1));
        assert_eq!(branch_of(&f.wt), None);
    }

    #[test]
    fn reconciliation_rejects_branch_switch_even_at_same_head() {
        let f = fixture();
        sh(&f.repo, &["branch", "other"]);
        let own = |_: &Path| Ownership::Own { task: "t".into() };
        let (_, plan) = reservation(&f.repo, "stage", &own).unwrap();
        release_reserved(&f.repo, "stage", &plan, &own).unwrap();
        // A same-HEAD branch is still a different symbolic branch and must
        // not be mistaken for completion of the original request.
        sh(&f.wt, &["switch", "-q", "other"]);
        let err = release_reserved(&f.repo, "stage", &plan, &own).unwrap_err();
        assert_eq!(err.code(), "release_reconciliation_required");
    }

    #[test]
    fn pending_plan_detects_head_change_before_detach() {
        let f = fixture();
        let own = |_: &Path| Ownership::Own { task: "t".into() };
        let (_, plan) = reservation(&f.repo, "stage", &own).unwrap();
        fs::write(f.wt.join("change"), "x").unwrap();
        sh(&f.wt, &["add", "change"]);
        sh(&f.wt, &["commit", "-q", "-m", "moved"]);
        let err = release_reserved(&f.repo, "stage", &plan, &own).unwrap_err();
        assert_eq!(err.code(), "worktree_head_changed");
    }

    #[test]
    fn advanced_branch_keeps_a_released_copy_detached_unless_it_is_ahead() {
        let f = fixture();
        release(&f.repo, "stage", &|_| Ownership::Own { task: "t".into() }).unwrap();
        sh(&f.repo, &["switch", "-q", "stage"]);
        fs::write(f.repo.join("a"), "2").unwrap();
        sh(&f.repo, &["commit", "-q", "-am", "two"]);
        sh(&f.repo, &["switch", "-q", "main"]);
        // The branch moved ahead of the released commit: re-attach follows it.
        assert_eq!(reattach(&f.wt, &f.repo), Reattach::Attached);
        assert_eq!(fs::read_to_string(f.wt.join("a")).unwrap(), "2");
    }

    #[test]
    fn idle_foreign_and_active_holders() {
        let f = fixture();
        let wt = f.wt.clone();
        let idle = |a: bool, b: bool| {
            move |_: &Path| Ownership::Cortex {
                task: "t2".into(),
                active: a,
                busy: b,
            }
        };
        // An active holder with an open command is waited for and left unchanged.
        let out = release(&f.repo, "stage", &idle(true, true)).unwrap();
        assert_eq!(
            out,
            Outcome::Waiting {
                task: "t2".into(),
                path: wt.clone()
            }
        );
        assert_eq!(branch_of(&f.wt).as_deref(), Some("stage"));
        // An active holder with unsaved changes is waited for too.
        fs::write(f.wt.join("dirty"), "x").unwrap();
        assert!(matches!(
            release(&f.repo, "stage", &idle(true, false)).unwrap(),
            Outcome::Waiting { .. }
        ));
        fs::remove_file(f.wt.join("dirty")).unwrap();
        // A foreign checkout is reported and untouched.
        let out = release(&f.repo, "stage", &|_| Ownership::Foreign).unwrap();
        assert_eq!(
            out,
            Outcome::Foreign {
                paths: vec![wt.clone()]
            }
        );
        assert_eq!(branch_of(&f.wt).as_deref(), Some("stage"));
        assert!(!admin_dir(&f.wt).unwrap().join(MARKER).exists());
        // A clean idle active holder is released.
        assert!(matches!(
            release(&f.repo, "stage", &idle(true, false)).unwrap(),
            Outcome::Released(_)
        ));
        // Nothing holds the branch any more.
        sh(&f.repo, &["switch", "-q", "stage"]);
        assert_eq!(
            release(&f.repo, "stage", &|_| Ownership::Foreign).unwrap(),
            Outcome::Free
        );
    }

    #[test]
    fn classification_reads_recorded_ownership_and_task_activity() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE task_workspaces(task_id TEXT, workspace_root TEXT);
             CREATE TABLE assignment_worktrees(task_id TEXT, plan_json TEXT);
             CREATE TABLE native_worktree_starts(state TEXT, plan_json TEXT, runtime_task_id TEXT);
             CREATE TABLE runtime_tasks(task_id TEXT, state TEXT);
             CREATE TABLE runtime_open_commands(task_id TEXT);
             INSERT INTO task_workspaces VALUES('mine','/w/mine');
             INSERT INTO assignment_worktrees VALUES('busy','{\"path\":\"/w/busy\"}');
             INSERT INTO native_worktree_starts VALUES('bound','{\"path\":\"/w/paused\"}','paused');
             INSERT INTO runtime_tasks VALUES('busy','EXECUTING'),('paused','PAUSED');
             INSERT INTO runtime_open_commands VALUES('busy');",
        )
        .unwrap();
        let c = |p: &str| classify(&db, "mine", Path::new(p));
        assert_eq!(
            c("/w/mine"),
            Ownership::Own {
                task: "mine".into()
            }
        );
        assert_eq!(
            c("/w/busy"),
            Ownership::Cortex {
                task: "busy".into(),
                active: true,
                busy: true
            }
        );
        assert_eq!(
            c("/w/paused"),
            Ownership::Cortex {
                task: "paused".into(),
                active: false,
                busy: false
            }
        );
        assert_eq!(c("/elsewhere"), Ownership::Foreign);
    }
}

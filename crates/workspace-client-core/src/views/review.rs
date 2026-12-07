//! Result, merge, diff, Code tree and worktree presentation.
use crate::{
    diff::{ChangeSet, DiffError, KeyedRows},
    model::*,
    store::{selectors::ColumnId, ProjectSummary, TaskView, WorkspaceIndex},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub use crate::store::selectors::task_changes as review_for;

const UNKNOWN: &str = crate::store::session_model::NOT_CONFIRMED;
const STALE: &str = "This result is stale. Request a new result or close the task as is";
const RESOLVE: &str = "Resolve the conflict first";

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
pub fn dir_name(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

pub fn checks_line(checks: &[Check], include_manual_skips: bool) -> String {
    let count = |outcome| {
        checks
            .iter()
            .filter(|c| {
                c.outcome == outcome
                    && (c.kind != Some(CheckKind::Manual)
                        || outcome == CheckOutcome::NotRun && include_manual_skips)
            })
            .count()
    };
    let parts: Vec<_> = [
        (CheckOutcome::Passed, "passed"),
        (CheckOutcome::Failed, "failed"),
        (CheckOutcome::NotRun, "not run"),
        (CheckOutcome::Unverified, "unverified"),
    ]
    .into_iter()
    .filter_map(|(outcome, label)| {
        let n = count(outcome);
        (n > 0).then(|| format!("{n} {label}"))
    })
    .collect();
    if !parts.is_empty() {
        parts.join(", ")
    } else if checks.iter().any(|c| c.kind == Some(CheckKind::Manual)) {
        "Check manually".into()
    } else {
        "No checks reported".into()
    }
}

pub fn open_checks(checks: &[Check]) -> impl Iterator<Item = &Check> {
    checks.iter().filter(|c| {
        c.blocking != Some(false)
            && c.kind != Some(CheckKind::Manual)
            && c.outcome != CheckOutcome::Passed
    })
}

pub fn needs_override(checks: &[Check]) -> bool {
    checks.is_empty() || open_checks(checks).next().is_some()
}

pub fn accepted_version_suffix(a: &Acceptance) -> String {
    let n = a.display_version.or(match a.version {
        AcceptanceVersion::Legacy(n) => Some(n),
        AcceptanceVersion::Exact(_) => None,
    });
    n.map_or_else(String::new, |n| format!(" v{n}"))
}

fn is_answer(r: &ResultRecord) -> bool {
    r.kind == Some(ResultKind::Answer)
        && r.acceptance_available == Some(true)
        && r.checks.is_empty()
}

pub fn result(view: &TaskView) -> Option<&ResultRecord> {
    view.overlay.as_ref()?.result.as_ref()
}
pub fn acceptance(view: &TaskView) -> Option<&Acceptance> {
    view.overlay.as_ref()?.acceptance.as_ref()
}
pub fn integration_facts(view: &TaskView) -> Option<&GitFacts> {
    view.overlay.as_ref()?.git.as_ref()
}

pub fn in_conflict(view: &TaskView) -> bool {
    view.presentation()
        .conflict
        .is_some_and(|c| c != ConflictState::None)
}

fn conflict_blocker(view: &TaskView) -> Option<String> {
    match view.presentation().conflict {
        Some(ConflictState::None) => None,
        Some(_) => Some(RESOLVE.into()),
        None => Some(UNKNOWN.into()),
    }
}

pub fn accept_needs_tick(view: &TaskView) -> bool {
    view.overlay
        .as_ref()
        .and_then(|o| o.review.as_ref()?.acknowledge_open_checks)
        .unwrap_or_else(|| result(view).is_some_and(|r| needs_override(&r.checks) && !is_answer(r)))
}

pub fn check_acceptance_blocker(checks: &[Check]) -> Option<&'static str> {
    if checks.is_empty() {
        Some("No checks reported. Run the required checks")
    } else if checks.iter().any(|c| c.running == Some(true)) {
        Some("Checks are running; wait for the recorded outcome")
    } else if open_checks(checks).any(|c| {
        c.technical_reason
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    }) {
        Some("Run the unpassed checks first. Only a recorded technical blocker permits acceptance")
    } else {
        None
    }
}

pub fn accept_blocked(view: &TaskView) -> Option<String> {
    let Some(r) = result(view) else {
        return Some("Available once a result is published".into());
    };
    if view.stale_result() {
        return Some("This version no longer matches the worktree. Request a new result".into());
    }
    if let Some(why) = conflict_blocker(view) {
        return Some(why);
    }
    if let Some(a) = acceptance(view) {
        let who = if a.automatic == Some(true) {
            "Automatically accepted"
        } else {
            "You accepted"
        };
        return Some(format!("{who}{}", accepted_version_suffix(a)));
    }
    let status = view.task.status;
    if matches!(
        status,
        Some(TaskStatus::Done | TaskStatus::ClosedUnverified)
    ) {
        return Some("This task is closed".into());
    }
    if let Some(review) = view
        .overlay
        .as_ref()
        .and_then(|o| o.review.as_ref())
        .filter(|r| !r.accept)
    {
        return Some(
            review
                .reason
                .clone()
                .unwrap_or_else(|| "Refresh this result before accepting".into()),
        );
    }
    let finished = matches!(status, Some(TaskStatus::Review | TaskStatus::ReadyToMerge));
    if r.acceptance_available == Some(false) {
        return Some(
            if finished {
                "Result evidence is unavailable. Request a new result"
            } else {
                "Available once this task finishes"
            }
            .into(),
        );
    }
    if !is_answer(r) {
        if let Some(why) = check_acceptance_blocker(&r.checks) {
            return Some(why.into());
        }
    }
    (!finished).then(|| "Available once this task finishes".into())
}

pub fn sentence(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() || text.ends_with(['.', '!', '?', '…']) {
        text.into()
    } else {
        format!("{text}.")
    }
}
pub fn changes_offered(view: &TaskView) -> bool {
    matches!(
        view.task.status,
        Some(TaskStatus::Review | TaskStatus::ReadyToMerge)
    ) && view.presentation().integration.is_none()
}
pub fn accept_offered(view: &TaskView) -> bool {
    view.task.status.is_some_and(|s| {
        !matches!(
            s,
            TaskStatus::Done
                | TaskStatus::ClosedUnverified
                | TaskStatus::Working
                | TaskStatus::Stopping
        )
    })
}

pub fn merge_blocked(view: &TaskView) -> Option<String> {
    match view.task.status {
        Some(TaskStatus::ClosedUnverified) => {
            return Some("This task is closed without verification".into())
        }
        Some(TaskStatus::Done) => {
            return Some(
                if view.presentation().work == Some(WorkState::Merged) {
                    "This task is already merged"
                } else {
                    "This task is closed"
                }
                .into(),
            )
        }
        _ => {}
    }
    if view.stale_result() {
        return Some(STALE.into());
    }
    if let Some(why) = conflict_blocker(view) {
        return Some(why);
    }
    if acceptance(view).is_none() {
        return Some(result(view).map_or_else(
            || "Available once this task has an accepted result".into(),
            |r| {
                format!(
                    "Accept v{} first. Accepting is your decision, merging is a Git action.",
                    r.version
                )
            },
        ));
    }
    (view.task.status != Some(TaskStatus::ReadyToMerge))
        .then(|| "Available in Ready to merge".into())
}

pub fn no_commit_reason(view: &TaskView) -> Option<String> {
    let location = match view.checkout()? {
        Checkout::Main { .. } => "the project folder",
        Checkout::Worktree { .. } => "its checkout",
    };
    Some(format!("Which files this task changed in {location} could not be confirmed, so they cannot be committed from here. Close as is, or commit in Git and use Done outside the app."))
}

pub fn finish_blocked(view: &TaskView) -> Option<String> {
    if view.stale_result() {
        return Some(STALE.into());
    }
    if let Some(git) = integration_facts(view) {
        if git.pending == Some(true) {
            return Some(git.reason.clone().unwrap_or_else(|| {
                "Checking this task’s files against its target branch…".into()
            }));
        }
        if git.already_in_target {
            return Some(format!(
                "Already in {}. Close the task instead.",
                git.target_branch
            ));
        }
        if git.same_branch == Some(true) {
            if git.commit_available != Some(true) {
                return git
                    .reason
                    .clone()
                    .or_else(|| no_commit_reason(view))
                    .or_else(|| Some(UNKNOWN.into()));
            }
            if let Some(why) = conflict_blocker(view) {
                return Some(why);
            }
            if acceptance(view).is_some() {
                return (view.task.status != Some(TaskStatus::ReadyToMerge))
                    .then(|| "Available after review".into());
            }
            return accept_blocked(view);
        }
    }
    if acceptance(view).is_some() || view.task.status != Some(TaskStatus::ReadyToMerge) {
        return merge_blocked(view);
    }
    conflict_blocker(view).or_else(|| accept_blocked(view))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewModel {
    pub checks: Option<String>,
    pub stale: bool,
    pub accept_offered: bool,
    pub changes_offered: bool,
    pub accept_needs_tick: bool,
    pub accept_blocked: Option<String>,
    pub finish_blocked: Option<String>,
    pub controls: MergeControls,
}
impl ReviewModel {
    pub fn from_task(view: &TaskView) -> Self {
        Self {
            checks: result(view).map(|r| checks_line(&r.checks, false)),
            stale: view.stale_result(),
            accept_offered: accept_offered(view),
            changes_offered: changes_offered(view),
            accept_needs_tick: accept_needs_tick(view),
            accept_blocked: accept_blocked(view),
            finish_blocked: finish_blocked(view),
            controls: merge_controls(view),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cx {
    None,
    Running,
    Failed,
    Done,
}

pub fn cx_of(view: &TaskView) -> Cx {
    match view.presentation().conflict {
        Some(ConflictState::Resolving) => Cx::Running,
        Some(ConflictState::Failed) => Cx::Failed,
        Some(ConflictState::Conflict) => Cx::None,
        _ if view
            .presentation()
            .merge
            .as_ref()
            .is_some_and(|m| m.finished == Some(true)) =>
        {
            Cx::Done
        }
        _ => Cx::None,
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MergeControls {
    pub uncertain: bool,
    pub active: bool,
    pub legacy: bool,
    pub finish: bool,
    pub abort: bool,
    pub handoff: bool,
    pub inspect: bool,
}

pub fn merge_controls(view: &TaskView) -> MergeControls {
    let facts = view.presentation();
    let Some(merge) = &facts.merge else {
        return MergeControls::default();
    };
    let state = merge.handoff.as_ref().map(|h| h.state.as_str());
    let bound = merge.conflict_id.as_ref().is_some_and(|id| !id.is_empty());
    let finished = merge.finished == Some(true);
    let git = merge.git_state.as_deref();
    let resolving = facts.conflict == Some(ConflictState::Resolving);
    let legacy = !bound && !finished && in_conflict(view);
    let uncertain = git == Some("unknown") || matches!(state, Some("unknown" | "dispatch_unknown"));
    let active = !uncertain && (state == Some("active") || resolving && bound);
    let manual =
        bound && !finished && !uncertain && !active && facts.conflict.is_some() && !resolving;
    let stopped = manual && git == Some("stopped");
    let execution = view.task.execution_id.is_some();
    MergeControls {
        uncertain,
        active,
        legacy,
        finish: manual && matches!(git, Some("stopped" | "completed")),
        abort: stopped,
        handoff: stopped && merge.handoff.is_none() && execution,
        inspect: !legacy
            && execution
            && (uncertain
                || merge
                    .fresh_checks
                    .as_ref()
                    .is_some_and(|c| c.state == "request_unknown")),
    }
}

pub fn file_resolved(file: &ConflictFile) -> bool {
    file.blocks
        .iter()
        .all(|b| b.choice.as_ref().is_some_and(|c| !c.is_empty()))
}
pub fn blocks_left(files: &[ConflictFile]) -> usize {
    files
        .iter()
        .flat_map(|f| &f.blocks)
        .filter(|b| b.choice.as_ref().is_none_or(String::is_empty))
        .count()
}
#[derive(Debug, PartialEq, Eq)]
pub struct ConflictFacts<'a> {
    pub left: usize,
    pub files: usize,
    pub resolved: usize,
    pub left_files: usize,
    pub first_open: Option<&'a str>,
}
pub fn conflict_facts(merge: &MergeConflict) -> Option<ConflictFacts<'_>> {
    let files = merge.files.as_ref()?;
    let mut open = files.iter().filter(|f| !file_resolved(f));
    let first = open.next();
    let left_files = usize::from(first.is_some()) + open.count();
    Some(ConflictFacts {
        left: blocks_left(files),
        files: files.len(),
        resolved: files.len() - left_files,
        left_files,
        first_open: first.or_else(|| files.first()).map(|f| f.path.as_str()),
    })
}

pub fn block_word(n: usize) -> String {
    format!("{n} block{} left", if n == 1 { "" } else { "s" })
}
pub fn conflict_line(merge: &MergeConflict) -> Option<String> {
    let f = conflict_facts(merge)?;
    Some(if f.left == 0 {
        "None left".into()
    } else {
        format!(
            "{} in {} file{}",
            block_word(f.left),
            f.left_files,
            if f.left_files == 1 { "" } else { "s" }
        )
    })
}
pub fn resolve_steps(file: &str) -> [String; 4] {
    [
        "Read both sides".into(),
        format!("Resolving {file}"),
        "Run the checks".into(),
        "Ready to merge".into(),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetOption {
    pub name: String,
    pub sub: Option<&'static str>,
}

pub fn target_options(repo: Option<&ProjectRepository>, view: &TaskView) -> Vec<TargetOption> {
    let mut out: Vec<TargetOption> = Vec::new();
    let mut add = |name: &str, sub| {
        if !out.iter().any(|r| r.name == name) {
            out.push(TargetOption {
                name: name.into(),
                sub,
            });
        }
    };
    if let Some(default) = view.project.default_branch.as_deref() {
        add(default, Some("Git default branch"));
    }
    for branch in repo.into_iter().flat_map(|r| &r.branches) {
        add(&branch.name, None);
    }
    if let Some(sprint) = &view.sprint {
        let proposed;
        let name = match sprint.target_branch.as_deref() {
            Some(name) => name,
            None => {
                let mut slug = String::new();
                let mut dash = false;
                for ch in sprint.description.to_lowercase().chars() {
                    if ch.is_ascii_alphanumeric() || ch == '_' {
                        slug.push(ch);
                        dash = false;
                    } else if !dash {
                        slug.push('-');
                        dash = true;
                    }
                }
                proposed = format!("sprint/{slug}");
                &proposed
            }
        };
        add(name, Some("Branch of this sprint"));
    }
    if !view.target.is_empty() {
        add(&view.target, Some("Chosen for this task"));
    }
    out
}

pub fn behind_target(checkout: Option<&RepositoryCheckout>, target: &str) -> Option<u64> {
    let c = checkout?;
    c.behind_of
        .get(target)
        .copied()
        .or_else(|| (c.base == target).then_some(c.behind))
}
pub fn kept_lines(file: &FileDiff) -> u64 {
    file.hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind != DiffLineKind::Ctx)
        .count() as u64
}
pub fn partial_diff(file: &FileDiff) -> bool {
    kept_lines(file) < file.add.saturating_add(file.del)
}
pub fn first_changed(file: &FileDiff) -> u64 {
    let lines = || file.hunks.iter().flat_map(|h| &h.lines);
    lines()
        .find(|l| l.kind == DiffLineKind::Add)
        .and_then(|l| l.new)
        .or_else(|| {
            lines()
                .find(|l| l.kind != DiffLineKind::Ctx)
                .and_then(|l| l.old)
        })
        .unwrap_or(1)
}
pub fn added_lines(file: Option<&FileDiff>) -> BTreeSet<u64> {
    file.into_iter()
        .flat_map(|f| &f.hunks)
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == DiffLineKind::Add)
        .filter_map(|l| l.new)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitRow {
    pub left: Option<DiffLine>,
    pub right: Option<DiffLine>,
}
pub fn split_rows(hunk: &DiffHunk) -> Vec<SplitRow> {
    let mut rows = Vec::new();
    let (mut dels, mut adds) = (Vec::<&DiffLine>::new(), Vec::<&DiffLine>::new());
    let flush = |rows: &mut Vec<_>, dels: &mut Vec<&DiffLine>, adds: &mut Vec<&DiffLine>| {
        for i in 0..dels.len().max(adds.len()) {
            rows.push(SplitRow {
                left: dels.get(i).map(|l| (*l).clone()),
                right: adds.get(i).map(|l| (*l).clone()),
            });
        }
        dels.clear();
        adds.clear();
    };
    for line in &hunk.lines {
        match line.kind {
            DiffLineKind::Del => {
                if !adds.is_empty() {
                    flush(&mut rows, &mut dels, &mut adds);
                }
                dels.push(line);
            }
            DiffLineKind::Add => adds.push(line),
            DiffLineKind::Ctx => {
                flush(&mut rows, &mut dels, &mut adds);
                rows.push(SplitRow {
                    left: Some(line.clone()),
                    right: Some(line.clone()),
                });
            }
        }
    }
    flush(&mut rows, &mut dels, &mut adds);
    rows
}

/// A line number is scoped to its side; use occurrence only for records without a unique coordinate.
pub type SplitKey = (Option<u64>, Option<u64>, usize);
pub fn reconcile_split_rows(
    rows: &mut KeyedRows<SplitKey, SplitRow>,
    hunk: &DiffHunk,
) -> ChangeSet<SplitKey, SplitRow> {
    let mut seen = BTreeMap::new();
    rows.reconcile(split_rows(hunk).into_iter().map(|row| {
        let old = row.left.as_ref().and_then(|l| l.old);
        let new = row.right.as_ref().and_then(|l| l.new);
        let n = seen.entry((old, new)).or_insert(0);
        let key = (old, new, *n);
        *n += 1;
        (key, row)
    }))
    .expect("line occurrences distinguish duplicate coordinates")
}
pub fn without_space(hunk: &DiffHunk) -> DiffHunk {
    let mut hunk = hunk.clone();
    hunk.lines
        .retain(|l| l.kind == DiffLineKind::Ctx || !l.text.trim().is_empty());
    hunk
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutFiles {
    pub diffs: Vec<FileDiff>,
    pub tree: Vec<String>,
}

fn sort_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    paths.dedup();
    paths
}

pub fn checkout_files(repo: &ProjectRepository, checkout: &RepositoryCheckout) -> CheckoutFiles {
    let diffs = if checkout.files.is_empty() {
        checkout
            .task_id
            .as_ref()
            .and_then(|id| repo.task_diffs.as_ref()?.get(id))
            .map_or_else(Vec::new, |d| d.files.clone())
    } else {
        checkout
            .files
            .iter()
            .map(|f| f.diff.clone())
            .collect::<Vec<_>>()
    };
    let tree = sort_paths(
        repo.tree
            .iter()
            .filter(|_| checkout.kind != CheckoutKind::Worktree)
            .chain(diffs.iter().map(|f| &f.path))
            .cloned(),
    );
    CheckoutFiles { diffs, tree }
}

/// Partial sources preserve original line numbers without allocating up to the
/// largest line number received over the wire. Missing lines are blank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceLines<'a> {
    Full(Vec<&'a str>),
    Partial(BTreeMap<u64, &'a str>),
}
impl<'a> SourceLines<'a> {
    pub fn line(&self, n: u64) -> Option<&'a str> {
        if n == 0 {
            return None;
        }
        match self {
            Self::Full(lines) => lines.get(usize::try_from(n - 1).ok()?).copied(),
            Self::Partial(lines) => {
                if n > *lines.last_key_value()?.0 {
                    None
                } else {
                    Some(lines.get(&n).copied().unwrap_or(""))
                }
            }
        }
    }
}
pub fn source_of<'a>(
    repo: &'a ProjectRepository,
    checkout: &'a RepositoryCheckout,
    diffs: &'a [FileDiff],
    path: &str,
) -> Option<SourceLines<'a>> {
    if let Some(text) = checkout.sources.get(path).or_else(|| {
        (checkout.kind != CheckoutKind::Worktree)
            .then(|| repo.sources.get(path))
            .flatten()
    }) {
        return Some(SourceLines::Full(
            text.strip_suffix('\n')
                .unwrap_or(text)
                .split('\n')
                .collect(),
        ));
    }
    let file = diffs
        .iter()
        .find(|f| f.path == path && !f.hunks.is_empty())?;
    Some(SourceLines::Partial(
        file.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter_map(|l| Some((l.new?, l.text.as_str())))
            .collect(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeKind {
    Dir,
    File,
    More,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub kind: TreeKind,
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub ignored: bool,
    pub lazy: bool,
    pub link: bool,
}
pub const READING_NOTE: &str = "Reading…";
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeTree {
    pub items: Vec<String>,
    pub ignored: BTreeSet<String>,
    pub lazy: BTreeSet<String>,
    pub links: BTreeSet<String>,
    pub notes: BTreeMap<String, String>,
}
pub enum FolderView<'a> {
    Loading,
    Read(&'a FolderRead),
}

pub fn more_words(more: u64, exact: bool) -> String {
    let digits = more.to_string();
    let mut count = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            count.push(',');
        }
        count.push(c);
    }
    format!(
        "{}{count} more not shown",
        if exact { "" } else { "At least " }
    )
}
pub fn all_dirs(paths: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    paths
        .iter()
        .flat_map(|p| p.match_indices('/').map(|(i, _)| &p[..i]))
        .filter(|p| seen.insert(*p))
        .map(str::to_owned)
        .collect()
}
pub fn code_tree<'a>(
    paths: &[String],
    overview: Option<&FolderOverview>,
    folders: impl IntoIterator<Item = (&'a str, FolderView<'a>)>,
) -> CodeTree {
    let mut tree = CodeTree::default();
    let mut items = paths.to_vec();
    let mut dirs = BTreeSet::new();
    let mut add = |path: String, dir, ignored| {
        if ignored == Some(true) {
            tree.ignored.insert(path.clone());
        }
        if dir {
            items.push(format!("{path}/"));
            dirs.insert(path);
        } else {
            items.push(path);
        }
    };
    if let Some(overview) = overview {
        for e in &overview.entries {
            add(e.path.clone(), e.dir, e.ignored);
        }
        if overview.truncated {
            tree.notes
                .insert(String::new(), "Some ignored files are not listed".into());
        }
    }
    for (dir, folder) in folders {
        match folder {
            FolderView::Loading => {
                tree.notes.insert(dir.into(), READING_NOTE.into());
            }
            FolderView::Read(FolderRead::Refused { message, .. }) => {
                tree.notes.insert(dir.into(), message.clone());
            }
            FolderView::Read(FolderRead::Listed {
                entries,
                more,
                exact,
                ..
            }) => {
                for e in entries {
                    let path = if dir.is_empty() {
                        e.name.clone()
                    } else {
                        format!("{dir}/{}", e.name)
                    };
                    if e.link == Some(true) {
                        tree.links.insert(path.clone());
                    }
                    add(path, e.dir, e.ignored);
                }
                if *more > 0 {
                    tree.notes.insert(dir.into(), more_words(*more, *exact));
                }
            }
        }
    }
    let known: BTreeSet<_> = all_dirs(paths).into_iter().collect();
    tree.lazy = dirs.difference(&known).cloned().collect();
    tree.items = sort_paths(items);
    tree
}
pub fn tree_rows(
    paths: &[String],
    collapsed: &BTreeSet<String>,
    tree: Option<&CodeTree>,
) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let mut ignored_under = BTreeSet::new();
    for item in tree.map_or(paths, |t| &t.items) {
        let folder = item.ends_with('/');
        let path = item.strip_suffix('/').unwrap_or(item);
        let parts: Vec<_> = path.split('/').collect();
        let dirs = if folder { parts.len() } else { parts.len() - 1 };
        let mut hidden = false;
        for d in 0..dirs {
            let dir = parts[..=d].join("/");
            if !hidden && seen.insert(dir.clone()) {
                let ignored = tree.is_some_and(|t| {
                    t.ignored.contains(&dir) || ignored_under.contains(&parts[..d].join("/"))
                });
                if ignored {
                    ignored_under.insert(dir.clone());
                }
                let lazy = tree.is_some_and(|t| t.lazy.contains(&dir));
                rows.push(TreeRow {
                    kind: TreeKind::Dir,
                    path: dir.clone(),
                    name: parts[d].into(),
                    depth: d,
                    ignored,
                    lazy,
                    link: false,
                });
            }
            if collapsed.contains(&dir) {
                hidden = true;
            }
        }
        if !folder && !hidden {
            let ignored = tree.is_some_and(|t| {
                t.ignored.contains(path) || ignored_under.contains(dir_name(path))
            });
            rows.push(TreeRow {
                kind: TreeKind::File,
                path: path.into(),
                name: file_name(path).into(),
                depth: dirs,
                ignored,
                lazy: false,
                link: tree.is_some_and(|t| t.links.contains(path)),
            });
        }
    }
    let Some(tree) = tree.filter(|t| !t.notes.is_empty()) else {
        return rows;
    };
    let mut out = Vec::new();
    let mut open = Vec::<String>::new();
    let append_note = |out: &mut Vec<_>, dir: String, depth| {
        if let Some(note) = tree.notes.get(&dir).filter(|s| !s.is_empty()) {
            out.push(TreeRow {
                kind: TreeKind::More,
                path: dir,
                name: note.clone(),
                depth,
                ignored: false,
                lazy: false,
                link: false,
            });
        }
    };
    for row in rows {
        while open.last().is_some_and(|parent| {
            !row.path
                .strip_prefix(parent)
                .is_some_and(|s| s.starts_with('/'))
        }) {
            let dir = open.pop().unwrap();
            let depth = dir.split('/').count();
            append_note(&mut out, dir, depth);
        }
        if row.kind == TreeKind::Dir && !collapsed.contains(&row.path) {
            open.push(row.path.clone());
        }
        out.push(row);
    }
    for dir in open.into_iter().rev() {
        let depth = dir.split('/').count();
        append_note(&mut out, dir, depth);
    }
    append_note(&mut out, String::new(), 0);
    out
}

pub type TreeKey = (TreeKind, String);
pub fn reconcile_tree_rows(
    rows: &mut KeyedRows<TreeKey, TreeRow>,
    next: Vec<TreeRow>,
) -> Result<ChangeSet<TreeKey, TreeRow>, DiffError<TreeKey>> {
    super::reconcile_rows(rows, next, |r| (r.kind, r.path.clone()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub line: u64,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFile {
    pub path: String,
    pub hits: Vec<SearchHit>,
}

pub fn search_files(
    repo: &ProjectRepository,
    checkout: &RepositoryCheckout,
    diffs: &[FileDiff],
    tree: &[String],
    query: &str,
    match_case: bool,
) -> (Vec<SearchFile>, usize) {
    if query.is_empty() {
        return (Vec::new(), 0);
    }
    let needle = if match_case {
        query.to_owned()
    } else {
        query.to_lowercase()
    };
    let mut files = Vec::new();
    let mut total = 0;
    for path in tree {
        let mut hits = Vec::new();
        let mut visit = |line, text: &str| {
            if if match_case {
                text.contains(&needle)
            } else {
                text.to_lowercase().contains(&needle)
            } {
                hits.push(SearchHit {
                    line,
                    text: text.into(),
                });
            }
        };
        match source_of(repo, checkout, diffs, path) {
            Some(SourceLines::Full(lines)) => {
                for (n, text) in lines.into_iter().enumerate() {
                    visit(n as u64 + 1, text);
                }
            }
            Some(SourceLines::Partial(lines)) => {
                for (n, text) in lines {
                    if n > 0 {
                        visit(n, text);
                    }
                }
            }
            None => {}
        }
        if !hits.is_empty() {
            total += hits.len();
            files.push(SearchFile {
                path: path.clone(),
                hits,
            });
        }
    }
    (files, total)
}

pub fn split_match<'a>(
    text: &'a str,
    query: &str,
    match_case: bool,
) -> (&'a str, &'a str, &'a str) {
    if query.is_empty() {
        return ("", "", text);
    }
    let haystack = if match_case {
        text.to_owned()
    } else {
        text.to_lowercase()
    };
    let needle = if match_case {
        query.to_owned()
    } else {
        query.to_lowercase()
    };
    let Some(at) = haystack.find(&needle) else {
        return (text, "", "");
    };
    // String#slice offsets are UTF-16. Round only an unrepresentable
    // surrogate split to the next scalar boundary in this UTF-8 API.
    let begin = haystack[..at].encode_utf16().count();
    let end = begin + query.encode_utf16().count();
    let byte_index = |units| {
        let mut offset = 0;
        for (i, c) in text.char_indices() {
            if offset >= units {
                return i;
            }
            offset += c.len_utf16();
        }
        text.len()
    };
    let (a, b) = (byte_index(begin), byte_index(end));
    (&text[..a], &text[a..b], &text[b..])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeState {
    pub label: &'static str,
    pub tone: &'static str,
    pub icon: &'static str,
    pub spin: bool,
}
pub fn worktree_state(
    checkout: &RepositoryCheckout,
    task: Option<&TaskView>,
) -> Option<WorktreeState> {
    let (label, tone, icon, spin) = match task {
        _ if checkout.unavailable == Some(true) => ("Unavailable", "st-warn", "alert", false),
        None => ("Orphaned", "st-warn", "alert", false),
        Some(t)
            if matches!(
                t.presentation().conflict,
                Some(ConflictState::Conflict | ConflictState::Failed)
            ) =>
        {
            ("Conflict", "st-bad", "alert", false)
        }
        Some(t) if t.presentation().work == Some(WorkState::Merged) => {
            ("Merged", "st-merge", "merge", false)
        }
        Some(t) if t.process() == Some(ProcessState::Live) => ("Active", "st-run", "loader", true),
        Some(t) if t.process().is_some() => ("Idle", "st-idle", "eye", false),
        Some(_) => return None,
    };
    Some(WorktreeState {
        label,
        tone,
        icon,
        spin,
    })
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorktreeKey {
    Checkout(String),
    Task(TaskKey),
}
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeRow {
    pub key: WorktreeKey,
    pub checkout: Option<RepositoryCheckout>,
    pub branch: String,
    pub path: String,
    pub task: Option<Arc<TaskView>>,
    pub label: String,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub state: Option<WorktreeState>,
}
pub fn worktree_rows(
    index: &WorkspaceIndex,
    summary: &ProjectSummary,
    repo: Option<&ProjectRepository>,
) -> Vec<WorktreeRow> {
    let project = ProjectKey {
        machine_id: summary.project.machine_id.clone(),
        project_id: summary.project.id.clone(),
    };
    let mut known = BTreeSet::new();
    let mut rows = Vec::new();
    for c in repo
        .into_iter()
        .flat_map(|r| &r.checkouts)
        .filter(|c| c.kind == CheckoutKind::Worktree)
    {
        let task = c.task_id.as_ref().and_then(|id| {
            index.task(&TaskKey {
                project: project.clone(),
                task_id: id.clone(),
            })
        });
        if let Some(t) = task {
            known.insert(t.key.clone());
        }
        rows.push(WorktreeRow {
            key: WorktreeKey::Checkout(c.id.clone()),
            checkout: Some(c.clone()),
            branch: c.branch.clone(),
            path: c.path.clone(),
            task: task.cloned(),
            label: task
                .and_then(|t| t.task.title.clone())
                .or_else(|| c.label.clone())
                .unwrap_or_else(|| "No task".into()),
            ahead: Some(c.ahead),
            behind: Some(c.behind),
            state: worktree_state(c, task.map(AsRef::as_ref)),
        });
    }
    for t in &summary.views {
        if known.contains(&t.key)
            || !matches!(
                t.column,
                ColumnId::Needs | ColumnId::Work | ColumnId::Review | ColumnId::Merge
            )
        {
            continue;
        }
        if let Some(Checkout::Worktree { branch, path, .. }) = t.checkout() {
            rows.push(WorktreeRow {
                key: WorktreeKey::Task(t.key.clone()),
                checkout: None,
                branch: branch.clone(),
                path: path.clone(),
                task: Some(t.clone()),
                label: t.title().into(),
                ahead: None,
                behind: None,
                state: Some(WorktreeState {
                    label: "No Git record",
                    tone: "st-idle",
                    icon: "help",
                    spin: false,
                }),
            });
        }
    }
    rows
}
pub fn default_checkout<'a>(
    repo: &'a ProjectRepository,
    id: Option<&str>,
) -> Option<&'a RepositoryCheckout> {
    match id {
        Some(id) => repo.checkouts.iter().find(|c| c.id == id),
        None => repo
            .checkouts
            .iter()
            .find(|c| {
                c.task_id.is_some()
                    && c.kind == CheckoutKind::Worktree
                    && c.unavailable != Some(true)
            })
            .or_else(|| repo.checkouts.first()),
    }
}
pub fn unavailable_checkout(index: &WorkspaceIndex, project: &ProjectKey, id: &str) -> bool {
    [&index.views, &index.planning, &index.archive].into_iter().flat_map(|rows| rows.rows()).any(|(key, view)| {
        &key.project == project && matches!(view.checkout(), Some(Checkout::Worktree { id: Some(bound), unavailable: Some(true), .. }) if bound == id)
    })
}

pub fn reconcile_worktree_rows(
    rows: &mut KeyedRows<WorktreeKey, WorktreeRow>,
    next: Vec<WorktreeRow>,
) -> Result<ChangeSet<WorktreeKey, WorktreeRow>, DiffError<WorktreeKey>> {
    super::reconcile_rows(rows, next, |r| r.key.clone())
}

pub fn reconcile_search_files(
    rows: &mut KeyedRows<String, SearchFile>,
    next: Vec<SearchFile>,
) -> Result<ChangeSet<String, SearchFile>, DiffError<String>> {
    super::reconcile_rows(rows, next, |r| r.path.clone())
}

pub fn reconcile_targets(
    rows: &mut KeyedRows<String, TargetOption>,
    next: Vec<TargetOption>,
) -> ChangeSet<String, TargetOption> {
    super::reconcile_rows(rows, next, |r| r.name.clone())
        .expect("target_options deduplicates branch names")
}

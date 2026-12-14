use crate::model::{
    ExecutionKey, ProjectFacts, ProjectKey, ReadIdentity, ReadScope, ReadState, RepositorySnapshot,
    TaskId, TaskKey, TaskOverlay,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsAuthority {
    Project,
    Task(TaskKey),
    Execution(ExecutionKey),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactsInstall {
    /// A sparse install does not acquire full-project authority by merging.
    pub authority: FactsAuthority,
    pub aggregate: ProjectFacts,
}

#[derive(Default)]
pub struct FactsReadOrder {
    projects: HashMap<ProjectKey, Position>,
}

#[derive(Default)]
struct Position {
    full: Option<u64>,
    tasks: HashMap<TaskId, u64>,
}

impl FactsReadOrder {
    pub fn forget(&mut self, project: &ProjectKey) {
        self.projects.remove(project);
    }

    /// The request allocated later supersedes only what it read.
    pub fn install(
        &mut self,
        previous: Option<&ProjectFacts>,
        read: &ReadIdentity,
        mut update: ProjectFacts,
    ) -> Option<FactsInstall> {
        let (project, selected, authority) = match &read.scope {
            ReadScope::Project(project) => (project, None, FactsAuthority::Project),
            ReadScope::Task(task) => (
                &task.project,
                Some(task),
                FactsAuthority::Task(task.clone()),
            ),
            ReadScope::Execution(execution) => (
                &execution.task.project,
                Some(&execution.task),
                FactsAuthority::Execution(execution.clone()),
            ),
            ReadScope::Machine(_) => return None,
        };
        let mut ids = HashSet::new();
        for overlay in &update.tasks {
            if !ids.insert(overlay.task_id.clone())
                || selected.is_some_and(|task| task.task_id != overlay.task_id)
                || matches!(&authority, FactsAuthority::Execution(key)
                    if overlay.execution_id.as_ref() != Some(&key.execution_id))
            {
                return None;
            }
        }
        let position = self.projects.entry(project.clone()).or_default();
        let order = read.order;
        if position.full.is_some_and(|full| order < full) {
            return None;
        }
        if let Some(task) = selected {
            if position
                .tasks
                .get(&task.task_id)
                .is_some_and(|&old| order < old)
            {
                return None;
            }
            position.tasks.insert(task.task_id.clone(), order);
            update.repository = previous.map_or(ReadState::Unread, |old| old.repository.clone());
            let mut rows = previous.map_or_else(Vec::new, |old| old.tasks.clone());
            let overlay = update.tasks.pop();
            // An execution read without a bound overlay observes workers, not
            // the absence of an already confirmed task or result overlay.
            if overlay.is_some() || !matches!(&authority, FactsAuthority::Execution(_)) {
                replace(&mut rows, &task.task_id, overlay);
            }
            update.tasks = rows;
        } else {
            position.full = Some(order);
            position.tasks.retain(|_, old| *old > order);
            if let Some(previous) = previous {
                // In particular retain newer *absences*. Keep the incoming
                // order for surviving rows, and append retained rows in their
                // earlier order, never in hash-map iteration order.
                let existing: HashMap<_, _> = previous
                    .tasks
                    .iter()
                    .map(|row| (&row.task_id, row))
                    .collect();
                update.tasks.retain_mut(|row| {
                    if !position.tasks.contains_key(&row.task_id) {
                        true
                    } else if let Some(old) = existing.get(&row.task_id) {
                        *row = (*old).clone();
                        true
                    } else {
                        false
                    }
                });
                update.tasks.extend(
                    previous
                        .tasks
                        .iter()
                        .filter(|row| {
                            position.tasks.contains_key(&row.task_id) && !ids.contains(&row.task_id)
                        })
                        .cloned(),
                );
            }
        }
        if let Some(previous) = previous {
            let previous: HashMap<_, _> = previous
                .tasks
                .iter()
                .map(|row| (&row.task_id, row))
                .collect();
            for row in &mut update.tasks {
                if let Some(was) = previous.get(&row.task_id) {
                    keep_settled(row, was);
                }
            }
        }
        Some(FactsInstall {
            authority,
            aggregate: update,
        })
    }
}

// A deferred observation of the same result is not new evidence. Never
// retain settled facts over a different execution or a different result.
fn keep_settled(now: &mut TaskOverlay, was: &TaskOverlay) {
    if now.execution_id != was.execution_id || now.execution_id.is_none() {
        return;
    }
    if now.recorded_edit_paths.is_none() {
        now.recorded_edit_paths.clone_from(&was.recorded_edit_paths);
    }
    let Some(settled) = was.result.as_ref() else {
        return;
    };
    let matches = |version, summary: Option<&str>, source: Option<&str>| {
        version == Some(settled.version)
            && summary == Some(settled.summary.as_str())
            && source.is_none_or(|source| settled.source_version.as_deref() == Some(source))
    };
    let same = now.result.as_ref().is_some_and(|result| {
        matches(
            Some(result.version),
            Some(&result.summary),
            result.source_version.as_deref(),
        )
    }) || now.pending_result.as_ref().is_some_and(|result| {
        matches(
            result.version,
            result.summary.as_deref(),
            result.source_version.as_deref(),
        )
    });
    if !same {
        return;
    }
    if now
        .review
        .as_ref()
        .is_some_and(|review| review.pending == Some(true))
        && was
            .review
            .as_ref()
            .is_some_and(|review| review.pending != Some(true))
    {
        now.result.clone_from(&was.result);
        now.pending_result = None;
        now.review.clone_from(&was.review);
        now.presentation
            .workspace_digest
            .clone_from(&was.presentation.workspace_digest);
    }
    if now
        .git
        .as_ref()
        .is_some_and(|git| git.pending == Some(true))
    {
        if let Some(git) = was.git.as_ref().filter(|git| git.pending != Some(true)) {
            let mut refreshing = git.clone();
            refreshing.refreshing = Some(true);
            now.git = Some(refreshing);
        }
    }
}

/// Keep a separately confirmed Git read over a board/facts refresh.
pub fn repository_value(
    dedicated: Option<&ReadState<RepositorySnapshot>>,
    facts: &ProjectFacts,
) -> ReadState<RepositorySnapshot> {
    dedicated.unwrap_or(&facts.repository).clone()
}

fn replace(rows: &mut Vec<TaskOverlay>, id: &TaskId, next: Option<TaskOverlay>) {
    if let Some(index) = rows.iter().position(|row| &row.task_id == id) {
        if let Some(next) = next {
            rows[index] = next;
        } else {
            rows.remove(index);
        }
    } else {
        rows.extend(next);
    }
}

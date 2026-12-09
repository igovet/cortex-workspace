//! The machine Board (board.tsx `MachineBoard`, `Board` and `Card`), without a toolkit:
//! the columns in the webview's order with each task card in its column, the card's one
//! next action and age, and which cards crossed to another column between two boards.

use super::{sprint::order_of, task_actions::automatic_acceptance_hold};
use crate::{
    model::*,
    store::{
        selectors::{same_branch, ColumnId, COLUMNS},
        session_model::{resume_state, ResumeAction},
        TaskView, WorkspaceIndex,
    },
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// One board column (`.col`): its cards in their places, or none (a collapsed strip).
#[derive(Debug, Clone, PartialEq)]
pub struct BoardColumn {
    pub id: ColumnId,
    pub label: String,
    pub icon: &'static str,
    pub tone: &'static str,
    pub cards: Vec<Arc<TaskView>>,
}

impl BoardColumn {
    /// An open column lists its cards; an empty one is a narrow strip with its name.
    pub fn open(&self) -> bool {
        !self.cards.is_empty()
    }
}

/// The machine Board: every visible column and the archived count (the Archive strip).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MachineBoard {
    pub columns: Vec<BoardColumn>,
    pub archived: usize,
    /// The scope names a project the machine does not have.
    pub missing_project: bool,
}

impl MachineBoard {
    pub fn task_count(&self) -> usize {
        self.columns.iter().map(|column| column.cards.len()).sum()
    }

    /// Where each card is: its column, by task.
    pub fn placement(&self) -> BTreeMap<TaskKey, ColumnId> {
        self.columns
            .iter()
            .flat_map(|column| {
                column
                    .cards
                    .iter()
                    .map(move |view| (view.key.clone(), column.id))
            })
            .collect()
    }
}

/// `inExecutionOrder`: each sprint's members sorted among the places they hold, by the
/// service's order (working first, then not started). Ties keep their order.
fn in_execution_order(views: Vec<Arc<TaskView>>, index: &WorkspaceIndex) -> Vec<Arc<TaskView>> {
    let mut groups: BTreeMap<SprintKey, (Vec<usize>, HashMap<TaskId, usize>)> = BTreeMap::new();
    for (at, view) in views.iter().enumerate() {
        let Some(sprint) = view.sprint.as_deref() else {
            continue;
        };
        let key = SprintKey {
            project: view.key.project.clone(),
            sprint_id: sprint.id.clone(),
        };
        let Some(order) = order_of(index, &key, sprint) else {
            continue;
        };
        let group = groups.entry(key).or_insert_with(|| {
            let ids = order
                .working
                .iter()
                .map(|w| &w.task_id)
                .chain(order.not_started.iter().map(|p| &p.task_id));
            let mut rank = HashMap::new();
            for (n, id) in ids.enumerate() {
                rank.insert(id.clone(), n);
            }
            (Vec::new(), rank)
        });
        group.0.push(at);
    }
    if groups.is_empty() {
        return views;
    }
    let mut out = views.clone();
    for (places, rank) in groups.values() {
        let mut members: Vec<(usize, Arc<TaskView>)> = places
            .iter()
            .enumerate()
            .map(|(n, &at)| (n, views[at].clone()))
            .collect();
        members.sort_by_key(|(n, view)| {
            (
                rank.get(&view.key.task_id).copied().unwrap_or(usize::MAX),
                *n,
            )
        });
        for (&at, (_, view)) in places.iter().zip(members) {
            out[at] = view;
        }
    }
    out
}

/// The Board of `machine`, all projects or one (`project`), as `MachineBoard` and
/// `Board` lay it out: Needs you, Not started, Working, Review, Ready to merge (or Ready
/// to finish), Done and, only when it has cards, Closed, not verified. Archived tasks are
/// counted for the Archive strip, never placed in a column.
pub fn machine_board(
    index: &WorkspaceIndex,
    machine: &MachineId,
    project: Option<&str>,
) -> MachineBoard {
    let summaries: Vec<_> = index
        .summaries
        .rows()
        .iter()
        .filter(|(key, _)| &key.machine_id == machine)
        .filter(|(key, _)| project.is_none_or(|id| key.project_id.as_str() == id))
        .map(|(_, summary)| summary.clone())
        .collect();
    let views: Vec<Arc<TaskView>> = summaries
        .iter()
        .flat_map(|summary| summary.views.iter().cloned())
        .collect();
    let mut columns = Vec::new();
    for (id, label, icon, tone) in COLUMNS {
        let cards: Vec<_> = views
            .iter()
            .filter(|view| view.column == id)
            .cloned()
            .collect();
        if id == ColumnId::ClosedUnverified && cards.is_empty() {
            continue;
        }
        let cards = in_execution_order(cards, index);
        let label = if id == ColumnId::Merge
            && cards
                .iter()
                .any(|view| view.has_git == Some(false) || same_branch(&view.task, &view.target))
        {
            "Ready to finish".to_owned()
        } else {
            label.to_owned()
        };
        columns.push(BoardColumn {
            id,
            label,
            icon,
            tone,
            cards,
        });
    }
    MachineBoard {
        columns,
        archived: summaries.iter().map(|summary| summary.archived).sum(),
        missing_project: project.is_some() && summaries.is_empty(),
    }
}

/// What the card's one action does: open the task (`go`), or run an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardActionKind {
    Go,
    Start,
    Resume,
    Continue,
}

/// The card's next action (board.tsx `primaryAction`): its label, what it does and
/// whether it is drawn as a line button (following running work) instead of primary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardAction {
    pub label: String,
    pub kind: CardActionKind,
    pub line: bool,
}

fn action(label: impl Into<String>, kind: CardActionKind) -> Option<CardAction> {
    Some(CardAction {
        label: label.into(),
        kind,
        line: false,
    })
}

/// The card's one next action, in the Conversation's attention order: answer or resolve
/// what waits, start a draft, resume a pause, continue a held interruption, review a
/// result, finish accepted work. Running work is followed in its conversation (Open).
/// Unknown tasks offer nothing until their state is confirmed.
pub fn card_action(view: &TaskView) -> Option<CardAction> {
    if view.unknown {
        return None;
    }
    let run = resume_state(view);
    let run_action = run.as_ref().and_then(|state| state.action);
    let conflicted = view
        .presentation()
        .conflict
        .is_some_and(|conflict| conflict != ConflictState::None);
    match view.column {
        ColumnId::Needs => {
            if automatic_acceptance_hold(view) {
                action("Review result", CardActionKind::Go)
            } else if run_action == Some(ResumeAction::ContinueTask) {
                action("Resume", CardActionKind::Resume)
            } else if run_action == Some(ResumeAction::RetryTask) {
                action("Continue", CardActionKind::Continue)
            } else if run.is_some() && !conflicted {
                action("Open", CardActionKind::Go)
            } else if conflicted {
                action("Resolve", CardActionKind::Go)
            } else if matches!(view.owner_decision, Some(Decision::Permission(_))) {
                action("Review", CardActionKind::Go)
            } else {
                action("Answer", CardActionKind::Go)
            }
        }
        ColumnId::Todo => action("Start", CardActionKind::Start),
        ColumnId::Work => {
            if run_action == Some(ResumeAction::ContinueTask) {
                action("Resume", CardActionKind::Resume)
            } else if view.task.status == Some(TaskStatus::Working) {
                Some(CardAction {
                    label: "Open".into(),
                    kind: CardActionKind::Go,
                    line: true,
                })
            } else {
                None
            }
        }
        ColumnId::Review => action("Review", CardActionKind::Go),
        ColumnId::Merge => {
            let git = view
                .overlay
                .as_ref()
                .and_then(|overlay| overlay.git.as_ref());
            let already = git.is_some_and(|git| git.already_in_target);
            let nothing = git.is_some_and(|git| {
                git.no_changes == Some(true) && git.commit_available != Some(true)
            });
            let label = if view.has_git == Some(false) || already || nothing {
                "Close task…".to_owned()
            } else if same_branch(&view.task, &view.target) {
                if git.is_some_and(|git| git.commit_available == Some(true)) {
                    format!("Commit to {}…", view.target)
                } else {
                    "Review task".to_owned()
                }
            } else {
                "Merge…".to_owned()
            };
            action(label, CardActionKind::Go)
        }
        _ => None,
    }
}

/// The card's age (`age` in selectors.ts): now, minutes, hours or days since `at`
/// (milliseconds), or nothing when the time is not known.
pub fn card_age(at: Option<i64>, now: i64) -> String {
    let Some(at) = at else {
        return String::new();
    };
    let seconds = (now - at).max(0) / 1000;
    if seconds < 60 {
        "now".into()
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// The cards that crossed to another column between `before` and `after`. A card that
/// appeared, left the board or only moved within its column did not cross.
pub fn crossings(before: &BTreeMap<TaskKey, ColumnId>, after: &MachineBoard) -> Vec<TaskKey> {
    after
        .placement()
        .into_iter()
        .filter(|(key, column)| before.get(key).is_some_and(|was| was != column))
        .map(|(key, _)| key)
        .collect()
}

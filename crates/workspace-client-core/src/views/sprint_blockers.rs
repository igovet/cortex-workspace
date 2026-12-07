//! Blocker analysis of confirmed sprint membership and dependency links.
use super::sprint::{automatic_queue, member, order_of};
use crate::{
    model::*,
    store::{
        live_graph::{graph_key, GraphStatus, LiveGraphKey, LiveGraphState},
        TaskView, WorkspaceIndex,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Clone, PartialEq)]
pub struct SprintBlocker {
    pub view: Arc<TaskView>,
    pub immediate: Vec<TaskId>,
    pub later: Vec<TaskId>,
    pub chain: Vec<TaskId>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SprintBlockerAnalysis {
    Offline,
    Incomplete,
    Cycle,
    Ready {
        blocked: usize,
        clear: usize,
        blockers: Vec<SprintBlocker>,
        outputs: BTreeMap<TaskId, String>,
        waiting: BTreeMap<TaskId, Vec<TaskId>>,
    },
}

pub fn deliverable_wait_text(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "invalid_deliverable_contract" => "The required output contract is invalid",
        "deliverable_missing" => "Waiting for the required output",
        "deliverable_not_declared" => "The required output was not declared",
        "deliverable_unreviewed" => "The required output is awaiting review",
        "deliverable_unverified" => "The required output is awaiting verification",
        "deliverable_producer_unsettled" => "Waiting for the task producing the required output",
        "deliverable_ambiguous" => "The required output has more than one match",
        "deliverable_stale_evidence" => "The evidence for the required output is out of date",
        "deliverable_invalid_evidence" => "The evidence for the required output is invalid",
        other if other.starts_with("deliverable_") => "The required output could not be confirmed",
        _ => return None,
    })
}

pub fn sprint_output_wait<'a>(
    sprint: &'a Sprint,
    task: &TaskId,
    pending: Option<&SprintOrderPending>,
) -> Option<&'a str> {
    if let Some(hold) = automatic_queue(sprint)
        .filter(|q| q.task_id.as_ref() == Some(task) && deliverable_wait_text(&q.code).is_some())
    {
        return Some(&hold.reason);
    }
    let pending = pending.filter(|p| &p.task_id == task && p.rank.is_none())?;
    deliverable_wait_text(pending.reason.as_deref()?)
}

/// The cache identity must be the one bound to its read, not a fresh key
/// supplied for an old reply. Unsupported service reads use saved links.
pub fn sprint_blockers(
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
    cached: Option<(&LiveGraphKey, &LiveGraphState)>,
) -> SprintBlockerAnalysis {
    use SprintBlockerAnalysis::*;
    if key.sprint_id != sprint.id || key.project.project_id != sprint.project_id {
        return Incomplete;
    }
    let Some(project) = index.summaries.get(&key.project) else {
        return Incomplete;
    };
    if project.offline {
        return Offline;
    }
    if project
        .project
        .issue
        .as_ref()
        .is_some_and(|s| !s.is_empty())
        || project.status.as_ref().is_some_and(|s| s.has_issue())
    {
        return Incomplete;
    }
    let roster_set: BTreeSet<_> = sprint.task_ids.iter().collect();
    let mut seen = BTreeSet::new();
    let roster: Vec<_> = sprint
        .task_ids
        .iter()
        .filter(|id| seen.insert(*id))
        .collect();
    let mut views = BTreeMap::new();
    for &id in &roster {
        let Some(view) = member(index, key, id)
            .filter(|v| !v.unknown && v.sprint.as_ref().is_some_and(|s| s.id == sprint.id))
        else {
            return Incomplete;
        };
        views.insert(id, view);
    }
    let graph = if let Some((bound, state)) =
        cached.filter(|(_, s)| s.status != GraphStatus::Unsupported)
    {
        let Some(graph) = state
            .confirmed()
            .filter(|g| g.complete && g.sprint_id == sprint.id && g.members.len() == roster.len())
        else {
            return Incomplete;
        };
        if *bound != graph_key(index, key, sprint) {
            return Incomplete;
        }
        Some(graph)
    } else {
        None
    };
    let mut links = BTreeMap::new();
    let mut link_order = Vec::new();
    let mut add = |id, deps: &[TaskId]| {
        let mut unique = BTreeSet::new();
        let ordered = deps
            .iter()
            .filter(|dep| unique.insert(*dep))
            .cloned()
            .collect::<Vec<_>>();
        link_order.push(id);
        links.insert(id, ordered).is_none()
    };
    if let Some(graph) = graph {
        for m in &graph.members {
            let Some(deps) = &m.dependencies else {
                return Incomplete;
            };
            if !roster_set.contains(&m.task_id)
                || m.read_status != LiveMemberRead::Confirmed
                || !add(&m.task_id, deps)
            {
                return Incomplete;
            }
        }
    } else {
        for &id in &roster {
            let Some(deps) = &views[id].task.dependencies else {
                return Incomplete;
            };
            add(id, deps);
        }
    }
    let mut downstream: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut incoming = BTreeMap::new();
    for id in link_order {
        let deps = &links[id];
        incoming.insert(id, deps.len());
        for dep in deps {
            let Some(&dep) = roster_set.get(dep) else {
                return Incomplete;
            };
            downstream.entry(dep).or_default().push(id);
        }
    }
    let mut order: Vec<_> = roster
        .iter()
        .copied()
        .filter(|id| incoming[id] == 0)
        .collect();
    let mut at = 0;
    while at < order.len() {
        for &next in downstream.get(order[at]).into_iter().flatten() {
            let left = incoming.get_mut(next).expect("all links are in the roster");
            *left -= 1;
            if *left == 0 {
                order.push(next);
            }
        }
        at += 1;
    }
    if order.len() != roster.len() {
        return Cycle;
    }

    let current_order = graph
        .map(|g| &g.order)
        .or_else(|| order_of(index, key, sprint))
        .filter(|o| o.mode == sprint.run_mode && o.queue_state == sprint.queue_state);
    let ordered: BTreeMap<_, _> = current_order
        .into_iter()
        .flat_map(|o| &o.not_started)
        .map(|p| (&p.task_id, p))
        .collect();
    let mut waiting = BTreeMap::new();
    let mut outputs = BTreeMap::new();
    let mut dependent_drafts: BTreeMap<TaskId, Vec<&TaskId>> = BTreeMap::new();
    let mut root_order = Vec::new();
    let mut clear = 0;
    for &id in &roster {
        let v = views[id];
        if v.task.status != Some(TaskStatus::Draft) || v.presentation().archive.is_some() {
            continue;
        }
        let deps: Vec<_> = links[id]
            .iter()
            .filter(|d| !views[*d].dependency_ready(Some(sprint.run_mode)))
            .cloned()
            .collect();
        if let Some(output) =
            sprint_output_wait(sprint, id, ordered.get(id).copied()).filter(|s| !s.is_empty())
        {
            outputs.insert(id.clone(), output.into());
        } else if deps.is_empty() {
            clear += 1;
        }
        for d in &deps {
            let next = dependent_drafts.entry(d.clone()).or_default();
            if next.is_empty() {
                root_order.push(d.clone());
            }
            next.push(id);
        }
        waiting.insert(id.clone(), deps);
    }
    let blocked = waiting.len() - clear;
    let mut blockers = Vec::new();
    for id in root_order
        .iter()
        .filter(|id| waiting.get(*id).is_none_or(Vec::is_empty))
    {
        let root = *roster_set.get(id).expect("root is a roster dependency");
        let mut paths = BTreeMap::from([(root, (0, None))]);
        let mut affected = Vec::new();
        let mut deepest = root;
        for current in &order {
            let Some((depth, _)) = paths.get(current).copied() else {
                continue;
            };
            for &next in dependent_drafts.get(*current).into_iter().flatten() {
                let previous = paths.get(next);
                if previous.is_some_and(|(d, _)| *d >= depth + 1) {
                    continue;
                }
                if previous.is_none() {
                    affected.push(next);
                }
                paths.insert(next, (depth + 1, Some(*current)));
                if depth + 1 > paths[deepest].0 {
                    deepest = next;
                }
            }
        }
        let (immediate, later): (Vec<_>, Vec<_>) = affected.into_iter().cloned().partition(|k| {
            !outputs.contains_key(k) && waiting[k].as_slice() == std::slice::from_ref(root)
        });
        let mut chain = Vec::new();
        let mut node = Some(deepest);
        while let Some(n) = node {
            chain.push(n.clone());
            node = paths[n].1;
        }
        chain.reverse();
        blockers.push(SprintBlocker {
            view: views[root].clone(),
            immediate,
            later,
            chain,
        });
    }
    blockers.sort_by_key(|b| {
        (
            std::cmp::Reverse(b.immediate.len() + b.later.len()),
            std::cmp::Reverse(b.immediate.len()),
        )
    });
    Ready {
        blocked,
        clear,
        blockers,
        outputs,
        waiting,
    }
}

impl SprintBlockerAnalysis {
    pub fn reconcile_rows(
        &self,
        rows: &mut crate::diff::KeyedRows<TaskKey, SprintBlocker>,
    ) -> crate::diff::ChangeSet<TaskKey, SprintBlocker> {
        let empty = Vec::new();
        let blockers = match self {
            Self::Ready { blockers, .. } => blockers,
            _ => &empty,
        };
        super::reconcile_rows(rows, blockers.iter().cloned(), |r| r.view.key.clone())
            .expect("blocker roots are unique")
    }
}

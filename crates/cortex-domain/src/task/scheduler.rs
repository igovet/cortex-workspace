//! Domain service (pure): which pending nodes may start now.
use super::aggregate::Task;
use super::node::{Node, NodeKind, NodeStatus};
use crate::kernel::NodeId;
use std::collections::HashMap;

fn status_by_plan_id(nodes: &[Node]) -> HashMap<&str, NodeStatus> {
    nodes.iter().map(|n| (n.plan().id(), n.status())).collect()
}

/// Nodes that can start now: pending, all dependencies completed, ordered by priority
/// (ascending) then plan order, capped so `running + started <= max_parallel`, and
/// write-scope-serialised against running and already-selected writers.
pub fn ready_nodes(nodes: &[Node], max_parallel: usize) -> Vec<NodeId> {
    let status = status_by_plan_id(nodes);
    let running = nodes.iter().filter(|n| n.status() == NodeStatus::Running).count();
    let mut slots = max_parallel.saturating_sub(running);
    let mut writers: Vec<&Node> =
        nodes.iter().filter(|n| n.status() == NodeStatus::Running && !n.plan().is_read_only()).collect();

    let mut candidates: Vec<&Node> = nodes
        .iter()
        .filter(|n| n.status() == NodeStatus::Pending)
        .filter(|n| n.plan().dependencies().iter().all(|d| status.get(d.as_str()) == Some(&NodeStatus::Completed)))
        .collect();
    candidates.sort_by_key(|n| (n.plan().priority(), n.order()));

    let mut out = Vec::new();
    for c in candidates {
        if slots == 0 {
            break;
        }
        if !c.plan().is_read_only() {
            if writers.iter().any(|w| w.plan().scope().overlaps(c.plan().scope())) {
                continue;
            }
            writers.push(c);
        }
        slots -= 1;
        out.push(c.id().clone());
    }
    out
}

/// The nodes that make up the current execution stage of `task`: the nodes of its plan plus the repair
/// node of the current review cycle. Reviews, repairs of other cycles and nodes dropped by a replan are history.
pub fn active_nodes(task: &Task, nodes: Vec<Node>) -> Vec<Node> {
    let Some(plan) = task.plan() else { return vec![] };
    let repair = Node::repair_id(task.revision(), task.review_cycle()).ok();
    nodes
        .into_iter()
        .filter(|n| match n.kind() {
            NodeKind::Execution => plan.node(n.plan().id()).is_some(),
            NodeKind::Repair => Some(n.id()) == repair.as_ref(),
            NodeKind::Review => false,
        })
        .collect()
}

/// Pending nodes that can never run because a dependency failed.
pub fn blocked_nodes(nodes: &[Node]) -> Vec<NodeId> {
    let status = status_by_plan_id(nodes);
    nodes
        .iter()
        .filter(|n| n.status() == NodeStatus::Pending)
        .filter(|n| n.plan().dependencies().iter().any(|d| status.get(d.as_str()) == Some(&NodeStatus::Failed)))
        .map(|n| n.id().clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planning::{PlanNode, WorkerResult};
    use crate::routing::{Effort, Route};
    use serde_json::json;

    /// Build a node in the given status through legal transitions only.
    fn n(id: &str, deps: &[&str], scope: &[&str], prio: u32, role: &str, st: NodeStatus, order: u32) -> Node {
        let p: PlanNode = serde_json::from_value(json!({"id":id,"role":role,"objective":"o","dependencies":deps,"scope":scope,"priority":prio})).unwrap();
        let mut node = Node::from_plan(p, order).unwrap();
        let route = Route::new("e", "m", Effort::Low).unwrap();
        let res = WorkerResult::from_value(&json!({"report":"r","summary":"s"})).unwrap();
        match st {
            NodeStatus::Pending => {}
            NodeStatus::Running => {
                node.start(route).unwrap();
            }
            NodeStatus::Completed => {
                node.start(route).unwrap();
                node.complete(res).unwrap();
            }
            NodeStatus::Failed => {
                node.fail("x").unwrap();
            }
        }
        node
    }
    fn ids(v: Vec<NodeId>) -> Vec<String> {
        v.into_iter().map(|i| i.plan_id().to_string()).collect()
    }
    use NodeStatus::*;

    #[test]
    fn deps_must_be_completed() {
        let nodes = vec![
            n("a", &[], &["a/"], 0, "general", Completed, 0),
            n("b", &["a"], &["b/"], 0, "general", Pending, 1),
            n("c", &["b"], &["c/"], 0, "general", Pending, 2),
            n("d", &["f"], &["d/"], 0, "general", Pending, 3),
            n("f", &[], &["f/"], 0, "general", Failed, 4),
        ];
        assert_eq!(ids(ready_nodes(&nodes, 4)), vec!["b"]);
    }
    #[test]
    fn priority_then_order_and_cap() {
        let nodes = vec![
            n("a", &[], &["a/"], 5, "explorer", Pending, 0),
            n("b", &[], &["b/"], 1, "explorer", Pending, 1),
            n("c", &[], &["c/"], 1, "explorer", Pending, 2),
        ];
        assert_eq!(ids(ready_nodes(&nodes, 2)), vec!["b", "c"]);
        assert_eq!(ids(ready_nodes(&nodes, 10)), vec!["b", "c", "a"]);
        assert!(ready_nodes(&nodes, 0).is_empty());
    }
    #[test]
    fn running_counts_against_cap() {
        let nodes = vec![
            n("r", &[], &["r/"], 0, "explorer", Running, 0),
            n("a", &[], &["a/"], 0, "explorer", Pending, 1),
            n("b", &[], &["b/"], 0, "explorer", Pending, 2),
        ];
        assert_eq!(ids(ready_nodes(&nodes, 2)), vec!["a"]);
        assert!(ready_nodes(&nodes, 1).is_empty());
    }
    #[test]
    fn overlapping_writers_serialised() {
        let nodes = vec![
            n("w1", &[], &["src/"], 0, "general", Running, 0),
            n("w2", &[], &["src/api/**"], 0, "general", Pending, 1),
            n("w3", &[], &["docs/"], 0, "general", Pending, 2),
            n("e1", &[], &["src/"], 0, "explorer", Pending, 3),
        ];
        assert_eq!(ids(ready_nodes(&nodes, 5)), vec!["w3", "e1"]);
    }
    #[test]
    fn overlap_among_selected_writers() {
        let nodes = vec![
            n("w1", &[], &["src/a.rs"], 0, "general", Pending, 0),
            n("w2", &[], &["src/*.rs"], 0, "general", Pending, 1),
            n("w3", &[], &["src/b.rs"], 0, "general", Pending, 2),
        ];
        assert_eq!(ids(ready_nodes(&nodes, 5)), vec!["w1", "w3"]);
    }
    #[test]
    fn active_nodes_are_plan_nodes_plus_the_current_repair() {
        use crate::planning::Plan;
        use crate::kernel::ProjectId;
        use crate::task::{Task, TaskOptions};
        let plan = Plan::from_value(&json!({"tasks":[{"id":"a","role":"general","objective":"o","scope":["a/"]}]})).unwrap();
        let (mut t, _) = Task::create(ProjectId::parse("p_1").unwrap(), "t", "g", TaskOptions::default()).unwrap();
        let all = |t: &Task| {
            let nodes = vec![
                n("a", &[], &["a/"], 0, "general", Completed, 0),
                n("old", &[], &["o/"], 0, "general", Failed, 1),
                Node::review(0, 1, 2, "r".into(), vec!["a/".into()]).unwrap(),
                Node::repair(0, 1, 3, "fix".into(), vec!["a/".into()], vec![]).unwrap(),
                Node::repair(0, 2, 4, "fix2".into(), vec!["a/".into()], vec![]).unwrap(),
            ];
            active_nodes(t, nodes).iter().map(|n| n.id().to_string()).collect::<Vec<_>>()
        };
        assert!(all(&t).is_empty(), "no plan, no active nodes");
        t.start_planning().unwrap();
        t.accept_plan(plan).unwrap();
        assert_eq!(all(&t), ["n_a"], "cycle 0 has no repair; reviews and dropped nodes are history");
        t.begin_review().unwrap();
        t.review_rejected().unwrap();
        assert_eq!(t.review_cycle(), 1);
        assert_eq!(all(&t), ["n_a", "n_repair_r0_c1"]);
        assert_eq!(t.next_review_cycle(), 2);
    }

    #[test]
    fn blocked() {
        let nodes = vec![
            n("a", &[], &["a"], 0, "general", Failed, 0),
            n("b", &["a"], &["b"], 0, "general", Pending, 1),
            n("c", &[], &["c"], 0, "general", Pending, 2),
        ];
        assert_eq!(ids(blocked_nodes(&nodes)), vec!["b"]);
    }
}

//! Domain service (pure): how an accepted plan changes the nodes already stored for a task.
//! Single owner of the first-plan / replan semantics; the `plan_submit` use case applies the result.
use super::Plan;
use crate::kernel::{DomainError, NodeId};
use crate::task::{Node, NodeKind, NodeStatus};

/// What to write after a plan was accepted.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeChanges {
    /// Nodes to store (fresh pending nodes for every plan node whose work is not already completed).
    pub put: Vec<Node>,
    /// Unfinished nodes dropped by a replan: they must be failed as superseded.
    pub supersede: Vec<NodeId>,
}

/// Error text recorded on superseded nodes.
pub const SUPERSEDED: &str = "superseded by replan";

/// Reconciles `existing` nodes with `plan`:
/// * a plan node whose stored node is `Completed` keeps that node (completed work is never discarded);
/// * every other plan node gets a fresh pending node (also over failed/pending/running leftovers);
/// * unfinished (`Pending`/`Running`) execution nodes missing from the plan are superseded;
/// * runtime-reserved review/repair nodes are never touched.
pub fn reconcile_nodes(existing: &[Node], plan: &Plan) -> Result<NodeChanges, DomainError> {
    let mut changes = NodeChanges::default();
    for (i, pn) in plan.tasks().iter().enumerate() {
        let fresh = Node::from_plan(pn.clone(), i as u32)?;
        let done = existing.iter().any(|e| e.id() == fresh.id() && e.status() == NodeStatus::Completed);
        if !done {
            changes.put.push(fresh);
        }
    }
    changes.supersede = existing
        .iter()
        .filter(|e| e.kind() == NodeKind::Execution)
        .filter(|e| matches!(e.status(), NodeStatus::Pending | NodeStatus::Running))
        .filter(|e| plan.node(e.plan().id()).is_none())
        .map(|e| e.id().clone())
        .collect();
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planning::WorkerResult;
    use crate::routing::{Effort, Route};
    use serde_json::json;

    fn plan(ids: &[&str]) -> Plan {
        let tasks: Vec<_> = ids.iter().map(|i| json!({"id":i,"role":"general","objective":"o","scope":[format!("{i}/")]})).collect();
        Plan::from_value(&json!({"tasks":tasks})).unwrap()
    }
    fn node(plan: &Plan, id: &str, status: NodeStatus) -> Node {
        let pn = plan.node(id).unwrap().clone();
        let mut n = Node::from_plan(pn, 0).unwrap();
        let route = Route::new("e", "m", Effort::Low).unwrap();
        match status {
            NodeStatus::Pending => {}
            NodeStatus::Running => {
                n.start(route).unwrap();
            }
            NodeStatus::Completed => {
                n.start(route).unwrap();
                n.complete(WorkerResult::from_value(&json!({"summary":"s","report":"r"})).unwrap()).unwrap();
            }
            NodeStatus::Failed => {
                n.fail("x").unwrap();
            }
        }
        n
    }
    fn ids(v: &[Node]) -> Vec<&str> {
        v.iter().map(|n| n.plan().id()).collect()
    }

    #[test]
    fn first_plan_puts_one_pending_node_per_plan_node_in_plan_order() {
        let p = plan(&["a", "b"]);
        let c = reconcile_nodes(&[], &p).unwrap();
        assert_eq!(ids(&c.put), ["a", "b"]);
        assert_eq!(c.put.iter().map(|n| n.order()).collect::<Vec<_>>(), [0, 1]);
        assert!(c.put.iter().all(|n| n.status() == NodeStatus::Pending));
        assert!(c.supersede.is_empty());
    }

    #[test]
    fn replan_keeps_completed_nodes_with_matching_ids() {
        let old = plan(&["a", "b"]);
        let existing = [node(&old, "a", NodeStatus::Completed), node(&old, "b", NodeStatus::Pending)];
        let c = reconcile_nodes(&existing, &plan(&["a", "b", "c"])).unwrap();
        assert_eq!(ids(&c.put), ["b", "c"], "completed `a` is not rewritten");
        assert!(c.supersede.is_empty());
    }

    #[test]
    fn failed_and_running_nodes_that_stay_in_the_plan_restart_fresh() {
        let old = plan(&["a", "b"]);
        let existing = [node(&old, "a", NodeStatus::Failed), node(&old, "b", NodeStatus::Running)];
        let c = reconcile_nodes(&existing, &old).unwrap();
        assert_eq!(ids(&c.put), ["a", "b"]);
        assert!(c.put.iter().all(|n| n.status() == NodeStatus::Pending && n.attempts() == 0));
        assert!(c.supersede.is_empty(), "they are replaced, not superseded");
    }

    #[test]
    fn unfinished_nodes_missing_from_the_new_plan_are_superseded() {
        let old = plan(&["a", "b", "c", "d"]);
        let existing = [
            node(&old, "a", NodeStatus::Pending),
            node(&old, "b", NodeStatus::Running),
            node(&old, "c", NodeStatus::Completed),
            node(&old, "d", NodeStatus::Failed),
        ];
        let c = reconcile_nodes(&existing, &plan(&["z"])).unwrap();
        assert_eq!(ids(&c.put), ["z"]);
        let sup: Vec<&str> = c.supersede.iter().map(|i| i.as_str()).collect();
        assert_eq!(sup, ["n_a", "n_b"], "completed and already failed nodes are left alone");
    }

    #[test]
    fn reserved_review_and_repair_nodes_are_untouched() {
        let review = Node::review(0, 1, 5, "check".into(), vec!["a/".into()]).unwrap();
        let repair = Node::repair(0, 1, 6, "fix".into(), vec!["a/".into()], vec![]).unwrap();
        assert_eq!((review.status(), repair.status()), (NodeStatus::Pending, NodeStatus::Pending));
        let c = reconcile_nodes(&[review, repair], &plan(&["a"])).unwrap();
        assert_eq!(ids(&c.put), ["a"]);
        assert!(c.supersede.is_empty());
    }
}

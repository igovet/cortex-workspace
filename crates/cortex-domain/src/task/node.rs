//! Node aggregate: one plan node being executed. It is a separate aggregate from `Task`
//! (referenced by id) because workers complete nodes concurrently from other processes
//! (MCP channels), each node having its own file/lock, so a Task-wide aggregate would
//! serialise unrelated writers.
use super::event::DomainEvent;
use crate::kernel::{DomainError, NodeId};
use crate::planning::{PlanNode, WorkerResult};
use crate::routing::Route;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
}

/// What a node is for: planned execution, the runtime-reserved review, or a repair spawned by a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Execution,
    Review,
    Repair,
}

const RESERVED_KEY: &str = "x_reserved";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    id: NodeId,
    /// Position in the plan (stable ordering).
    #[serde(default)]
    order: u32,
    plan: PlanNode,
    #[serde(default)]
    status: NodeStatus,
    #[serde(default)]
    attempts: u32,
    /// Routes already tried (most recent last); a retry must avoid them.
    #[serde(default)]
    tried_routes: Vec<Route>,
    #[serde(default)]
    route: Option<Route>,
    #[serde(default)]
    result: Option<WorkerResult>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    finished_at: Option<DateTime<Utc>>,
}

impl Node {
    pub fn from_plan(plan: PlanNode, order: u32) -> Result<Self, DomainError> {
        Ok(Self {
            id: NodeId::from_plan(plan.id())?,
            order,
            plan,
            status: NodeStatus::Pending,
            attempts: 0,
            tried_routes: vec![],
            route: None,
            result: None,
            error: None,
            started_at: None,
            finished_at: None,
        })
    }

    fn reserved(
        kind: &str,
        id: String,
        order: u32,
        objective: String,
        scope: Vec<String>,
        extra: serde_json::Value,
    ) -> Result<Self, DomainError> {
        let mut v = serde_json::json!({"id": id, "role": if kind == "review" { "explorer" } else { "general" },
            "objective": objective, "scope": scope, RESERVED_KEY: kind});
        if kind == "review" {
            v["model"] = "deep".into();
            v["work_kind"] = "review".into();
            v["read_only"] = true.into();
        }
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        let plan: PlanNode = serde_json::from_value(v).map_err(|e| DomainError::Invalid(e.to_string()))?;
        Self::from_plan(plan, order)
    }

    /// Id of the reserved review node of `revision`/`cycle` (cycles start at 1).
    pub fn review_id(revision: u32, cycle: u32) -> Result<NodeId, DomainError> {
        NodeId::from_plan(&format!("review_r{revision}_c{cycle}"))
    }

    /// Id of the reserved repair node of `revision`/`cycle` (cycles start at 1).
    pub fn repair_id(revision: u32, cycle: u32) -> Result<NodeId, DomainError> {
        NodeId::from_plan(&format!("repair_r{revision}_c{cycle}"))
    }

    /// The runtime-reserved review of `revision`/`cycle`: read-only, deep tier.
    pub fn review(revision: u32, cycle: u32, order: u32, objective: String, scope: Vec<String>) -> Result<Self, DomainError> {
        Self::reserved("review", Self::review_id(revision, cycle)?.plan_id().to_string(), order, objective, scope, serde_json::json!({}))
    }

    /// A repair assignment for review findings: a `general` writer over the reviewed scope.
    pub fn repair(
        revision: u32,
        cycle: u32,
        order: u32,
        objective: String,
        scope: Vec<String>,
        competencies: Vec<String>,
    ) -> Result<Self, DomainError> {
        Self::reserved(
            "repair",
            Self::repair_id(revision, cycle)?.plan_id().to_string(),
            order,
            objective,
            scope,
            serde_json::json!({"competencies": competencies}),
        )
    }

    pub fn kind(&self) -> NodeKind {
        match self.plan.extra().get(RESERVED_KEY).and_then(|v| v.as_str()) {
            Some("review") => NodeKind::Review,
            Some("repair") => NodeKind::Repair,
            _ => NodeKind::Execution,
        }
    }

    pub fn id(&self) -> &NodeId {
        &self.id
    }
    pub fn order(&self) -> u32 {
        self.order
    }
    pub fn plan(&self) -> &PlanNode {
        &self.plan
    }
    pub fn status(&self) -> NodeStatus {
        self.status
    }
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
    pub fn tried_routes(&self) -> &[Route] {
        &self.tried_routes
    }
    pub fn route(&self) -> Option<&Route> {
        self.route.as_ref()
    }
    pub fn result(&self) -> Option<&WorkerResult> {
        self.result.as_ref()
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn started_at(&self) -> Option<DateTime<Utc>> {
        self.started_at
    }
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.finished_at
    }

    fn illegal<T>(&self, action: &str) -> Result<T, DomainError> {
        Err(DomainError::IllegalTransition { from: format!("{:?}", self.status).to_lowercase(), action: format!("{action} node {}", self.id) })
    }

    /// Pending -> Running on `route`.
    pub fn start(&mut self, route: Route) -> Result<DomainEvent, DomainError> {
        if self.status != NodeStatus::Pending {
            return self.illegal("start");
        }
        let now = Utc::now();
        self.status = NodeStatus::Running;
        self.attempts += 1;
        self.tried_routes.push(route.clone());
        self.route = Some(route.clone());
        self.started_at = Some(now);
        self.error = None;
        Ok(DomainEvent::NodeStarted { node_id: self.id.clone(), route, attempt: self.attempts, at: now })
    }

    /// Running -> Completed.
    pub fn complete(&mut self, result: WorkerResult) -> Result<DomainEvent, DomainError> {
        if self.status != NodeStatus::Running {
            return self.illegal("complete");
        }
        let now = Utc::now();
        let summary = result.summary().to_string();
        self.status = NodeStatus::Completed;
        self.result = Some(result);
        self.finished_at = Some(now);
        Ok(DomainEvent::NodeCompleted { node_id: self.id.clone(), summary, at: now })
    }

    /// Running | Pending -> Failed (a pending node fails when its dependency failed).
    pub fn fail(&mut self, error: impl Into<String>) -> Result<DomainEvent, DomainError> {
        if !matches!(self.status, NodeStatus::Running | NodeStatus::Pending) {
            return self.illegal("fail");
        }
        let now = Utc::now();
        let error = error.into();
        self.status = NodeStatus::Failed;
        self.error = Some(error.clone());
        self.finished_at = Some(now);
        Ok(DomainEvent::NodeFailed { node_id: self.id.clone(), error, at: now })
    }

    /// Running -> Running on another route because the previous one could not even open a session.
    /// Not an attempt: `attempts` is unchanged (it is the budget for "ran but gave no result").
    pub fn reroute(&mut self, route: Route) -> Result<DomainEvent, DomainError> {
        if self.status != NodeStatus::Running {
            return self.illegal("reroute");
        }
        self.tried_routes.push(route.clone());
        self.route = Some(route.clone());
        Ok(DomainEvent::NodeStarted { node_id: self.id.clone(), route, attempt: self.attempts, at: Utc::now() })
    }

    /// Failed | Running (interrupted) -> Pending for a retry; keeps `tried_routes`.
    pub fn reset_for_retry(&mut self) -> Result<(), DomainError> {
        if !matches!(self.status, NodeStatus::Failed | NodeStatus::Running) {
            return self.illegal("retry");
        }
        self.status = NodeStatus::Pending;
        self.route = None;
        self.finished_at = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Effort;
    use serde_json::json;

    pub fn plan_node(id: &str) -> PlanNode {
        serde_json::from_value(json!({"id":id,"role":"general","objective":"o","scope":["x"]})).unwrap()
    }
    fn route(m: &str) -> Route {
        Route::new("e", m, Effort::Low).unwrap()
    }
    fn result() -> WorkerResult {
        WorkerResult::from_value(&json!({"report":"r","summary":"s"})).unwrap()
    }
    fn node() -> Node {
        Node::from_plan(plan_node("a"), 0).unwrap()
    }

    #[test]
    fn lifecycle_emits_events() {
        let mut n = node();
        assert_eq!(n.id().as_str(), "n_a");
        assert!(matches!(n.start(route("m1")).unwrap(), DomainEvent::NodeStarted { attempt: 1, .. }));
        assert_eq!(n.status(), NodeStatus::Running);
        assert!(matches!(n.fail("boom").unwrap(), DomainEvent::NodeFailed { .. }));
        n.reset_for_retry().unwrap();
        n.start(route("m2")).unwrap();
        assert_eq!((n.attempts(), n.tried_routes().len()), (2, 2));
        assert!(matches!(n.complete(result()).unwrap(), DomainEvent::NodeCompleted { .. }));
        assert_eq!(n.status(), NodeStatus::Completed);
        let back: Node = serde_json::from_str(&serde_json::to_string(&n).unwrap()).unwrap();
        assert_eq!(back, n);
    }

    #[test]
    fn reroute_swaps_the_route_without_consuming_an_attempt() {
        let mut n = node();
        assert!(n.reroute(route("m0")).is_err(), "only a running node can be rerouted");
        n.start(route("m1")).unwrap();
        let ev = n.reroute(route("m2")).unwrap();
        assert!(matches!(ev, DomainEvent::NodeStarted { attempt: 1, .. }));
        assert_eq!((n.status(), n.attempts()), (NodeStatus::Running, 1));
        assert_eq!(n.route(), Some(&route("m2")));
        assert_eq!(n.tried_routes(), &[route("m1"), route("m2")]);
        n.complete(result()).unwrap();
        assert!(n.reroute(route("m3")).is_err());
    }

    #[test]
    fn illegal_transitions() {
        let mut n = node();
        assert!(n.complete(result()).is_err(), "pending cannot complete");
        assert!(n.reset_for_retry().is_err());
        n.start(route("m")).unwrap();
        assert!(n.start(route("m")).is_err(), "no double start");
        n.complete(result()).unwrap();
        assert!(n.fail("x").is_err(), "completed is final");
        assert!(n.start(route("m")).is_err());
        assert!(n.reset_for_retry().is_err());
        assert_eq!(n.attempts(), 1);
    }

    #[test]
    fn pending_may_fail_for_blocked_dependency() {
        let mut n = node();
        n.fail("dependency failed").unwrap();
        assert_eq!(n.error(), Some("dependency failed"));
    }

    #[test]
    fn reserved_review_and_repair_nodes() {
        let r = Node::review(1, 2, 7, "check".into(), vec!["src/**".into()]).unwrap();
        assert_eq!(r.id().as_str(), "n_review_r1_c2");
        assert_eq!(r.kind(), NodeKind::Review);
        assert!(r.plan().is_read_only());
        assert_eq!(r.order(), 7);
        assert_eq!(r.plan().work_kind(), Some("review"));
        let w = Node::repair(0, 1, 9, "fix".into(), vec!["src/**".into()], vec![]).unwrap();
        assert_eq!(w.id().as_str(), "n_repair_r0_c1");
        assert_eq!(Node::review_id(1, 2).unwrap().as_str(), "n_review_r1_c2");
        assert_eq!(Node::repair_id(0, 1).unwrap(), *w.id());
        assert_eq!(w.kind(), NodeKind::Repair);
        assert!(!w.plan().is_read_only());
        assert_eq!(node().kind(), NodeKind::Execution);
        assert!(Node::review(0, 1, 0, " ".into(), vec!["x".into()]).is_err());
        assert!(Node::review(0, 1, 0, "o".into(), vec![]).is_err());
        let back: Node = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.kind(), NodeKind::Review);
    }
}

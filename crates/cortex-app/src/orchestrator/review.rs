//! Review phase: the reserved reviewer node, its verdict and the repair cycle.
use super::*;
use crate::error::AppError;

impl Orchestrator {
    pub(super) async fn reviewing(self: &Arc<Self>, task: &Task) -> AppResult<()> {
        let cycle = task.next_review_cycle();
        let id = Node::review_id(task.revision(), cycle)?;
        let nodes = self.nodes()?;
        if !nodes.iter().any(|n| n.id() == &id) {
            let authored: Vec<&Node> = nodes.iter().filter(|n| n.kind() != NodeKind::Review && !n.plan().is_read_only() && n.status() == NodeStatus::Completed).collect();
            let mut scope: Vec<String> = vec![];
            for n in &authored {
                for p in n.plan().scope().patterns() {
                    if !scope.contains(p) {
                        scope.push(p.clone());
                    }
                }
            }
            if scope.is_empty() {
                scope.push("**".into());
            }
            let objective = format!(
                "Independently review the completed work for the task goal:\n{}\n\nReview the changes of: {}. Check correctness, regressions, security and missing tests. Submit `result_submit` with verdict APPROVE, REQUEST_CHANGES or BLOCK and concrete findings.",
                task.goal(),
                authored.iter().map(|n| n.plan().id()).collect::<Vec<_>>().join(", ")
            );
            NodeRepo::put(&*self.store, &self.at, &Node::review(task.revision(), cycle, nodes.len() as u32, objective, scope)?)?;
        }
        loop {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let node = NodeRepo::get(&*self.store, &self.at, &id)?.ok_or_else(|| AppError::NotFound("review node".into()))?;
            match node.status() {
                NodeStatus::Running => {
                    // interrupted by a restart
                    self.node_tx(&id, &mut |n| {
                        n.reset_for_retry()?;
                        Ok(DomainEvent::note("review restarted after interruption"))
                    })?;
                }
                NodeStatus::Pending => {
                    if self.start_node(&id, task)? {
                        self.clone().run_node(id.clone()).await;
                    }
                }
                NodeStatus::Failed => {
                    self.note("review could not be completed; continuing to verification");
                    self.tx(&mut |t| t.review_approved())?;
                    return Ok(());
                }
                NodeStatus::Completed => return self.apply_verdict(task, &node),
            }
        }
    }

    pub(super) fn apply_verdict(&self, task: &Task, review: &Node) -> AppResult<()> {
        let result = review.result();
        match result.and_then(|r| r.verdict()) {
            Some(Verdict::Approve) => {
                self.tx(&mut |t| t.review_approved())?;
            }
            Some(Verdict::RequestChanges | Verdict::Block) if task.can_repair() => {
                let findings = result.map(|r| r.findings().iter().map(|f| f.as_str().map(String::from).unwrap_or_else(|| f.to_string())).collect::<Vec<_>>()).unwrap_or_default();
                let summary = result.map(|r| r.summary().to_string()).unwrap_or_default();
                let nodes = self.nodes()?;
                let authored: Vec<&Node> = nodes.iter().filter(|n| review.id() != n.id() && n.kind() != NodeKind::Review && !n.plan().is_read_only()).collect();
                let mut scope: Vec<String> = review.plan().scope().patterns().to_vec();
                scope.dedup();
                let mut comps: Vec<String> = vec![];
                for n in &authored {
                    for c in n.plan().competencies() {
                        if !comps.contains(&c.as_str().to_string()) {
                            comps.push(c.as_str().to_string());
                        }
                    }
                }
                let objective = format!(
                    "Repair the findings of the independent review (task goal: {}).\nReview summary: {summary}\nFindings:\n{}",
                    task.goal(),
                    if findings.is_empty() { "- (none itemised; see the review summary)".into() } else { findings.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n") }
                );
                let updated = self.tx(&mut |t| t.review_rejected())?;
                let repair = Node::repair(task.revision(), updated.review_cycle(), nodes.len() as u32, objective, scope, comps)?;
                NodeRepo::put(&*self.store, &self.at, &repair)?;
            }
            other => {
                self.note(format!("review verdict {other:?} not repairable (budget exhausted or incomplete); continuing with findings unresolved"));
                self.tx(&mut |t| t.review_approved())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    #[tokio::test]
    async fn request_changes_spawns_a_repair_and_a_second_review() {
        let reviews = Arc::new(AtomicUsize::new(0));
        let rv = reviews.clone();
        let r = setup("Build", move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"],"competencies":["testing"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                if rv.fetch_add(1, Ordering::SeqCst) == 0 {
                    c.review("REQUEST_CHANGES", vec!["null deref in a/x.rs"]);
                } else {
                    c.review("APPROVE", vec![]);
                }
            } else {
                if c.node().as_deref() == Some("repair_r0_c1") {
                    assert!(c.prompt.contains("null deref in a/x.rs"), "{}", c.prompt);
                }
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.review_cycle(), 1);
        assert_eq!(reviews.load(Ordering::SeqCst), 2);
        let repair = r.node("repair_r0_c1");
        assert_eq!(repair.kind(), NodeKind::Repair);
        assert_eq!(repair.status(), NodeStatus::Completed);
        assert!(repair.plan().objective().contains("null deref"));
        assert_eq!(repair.plan().competencies().len(), 1, "inherits competencies of the authors");
        // second review used a different node id
        assert!(r.nodes().iter().any(|n| n.id().as_str() == "n_review_r0_c2"));
    }

    #[tokio::test]
    async fn review_budget_is_bounded_then_continues() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("BLOCK", vec!["still broken"]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(t.review_cycle(), MAX_REVIEW_CYCLES);
    }

}

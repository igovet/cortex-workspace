//! Coordinator use cases: plan, answer, synthesis, verification, replan, context.
use super::*;

impl<S: Ports> CortexTools<S> {
    pub(super) fn plan_submit(&self, a: &Value) -> R {
        let plan = Plan::from_value(a.get("plan").unwrap_or(&Value::Null)).map_err(dom)?;
        let nodes = nodes_from_plan(&plan).map_err(dom)?;
        // Dry run on a copy: refuse (e.g. not Planning) before any node is written.
        self.task()?.accept_plan(plan.clone()).map_err(dom)?;
        let existing = self.nodes()?;
        let keep = |id: &NodeId| existing.iter().any(|e| e.id() == id && e.status() == NodeStatus::Completed);
        for n in nodes.iter().filter(|n| !keep(n.id())) {
            NodeRepo::put(&*self.store, self.at(), n).map_err(port)?;
        }
        // A replan supersedes unfinished nodes that the new plan dropped.
        for e in existing.iter().filter(|e| e.status() != NodeStatus::Completed && !nodes.iter().any(|n| n.id() == e.id())) {
            if e.status() != NodeStatus::Failed {
                let (_, ev) = self.update_node(e.id(), |n| n.fail("superseded by replan"))?;
                let _ = ev;
            }
        }
        let (task, _) = self.update_task(|t| t.accept_plan(plan.clone()))?;
        self.log(&DomainEvent::PlanAccepted { task_id: task.id().clone(), nodes: nodes.len() as u32, at: Utc::now() })?;
        let ids: Vec<&str> = nodes.iter().map(|n| n.id().as_str()).collect();
        Ok(ToolOutput::text(format!(
            "Plan accepted: {} task(s). The task is now {}. End your turn; the runtime schedules the workers.",
            nodes.len(),
            task.state().as_str()
        ))
        .with_structured(json!({"state": task.state().as_str(), "nodes": ids})))
    }

    pub(super) fn answer_submit(&self, a: &Value) -> R {
        let text = req_str(a, "text")?;
        let (task, _) = self.update_task(|t| t.complete_with_answer(text))?;
        Ok(ToolOutput::text("Answer recorded; the task is completed.").with_structured(json!({"state": task.state().as_str()})))
    }

    pub(super) fn synthesis_submit(&self, a: &Value) -> R {
        let mut v = a.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("request_key");
        }
        let synthesis = Synthesis::from_value(&v).map_err(dom)?;
        let (task, _) = self.update_task(|t| t.complete_with_synthesis(synthesis.clone()))?;
        Ok(ToolOutput::text("Synthesis recorded; the task is completed.").with_structured(json!({"state": task.state().as_str()})))
    }

    pub(super) fn verification_submit(&self, a: &Value) -> R {
        let commands: Vec<Vec<String>> = match a.get("verification").and_then(Value::as_array) {
            Some(rows) => rows
                .iter()
                .map(|r| {
                    r.as_array()
                        .ok_or_else(|| ToolError::Invalid("`verification` must be a list of argv lists".into()))?
                        .iter()
                        .map(|x| x.as_str().map(str::to_string).ok_or_else(|| ToolError::Invalid("argv items must be strings".into())))
                        .collect()
                })
                .collect::<Result<_, ToolError>>()?,
            None => return Err(ToolError::Invalid("`verification` is required".into())),
        };
        let n = commands.len();
        self.update_task(|t| t.revise_verification(commands.clone()))?;
        Ok(ToolOutput::text(format!("Verification commands replaced ({n}); the runtime verifies again.")))
    }

    pub(super) fn replan_request(&self, a: &Value) -> R {
        let reason = req_str(a, "reason")?;
        let (task, _) = self.update_task(|t| t.request_replan())?;
        self.log(&DomainEvent::note(format!("replan requested: {reason}")))?;
        Ok(ToolOutput::text("Replan requested; end your turn. The coordinator will be asked for a new plan.")
            .with_structured(json!({"state": task.state().as_str(), "replans": task.replans()})))
    }

    pub(super) fn task_get_context(&self) -> R {
        let task = self.task()?;
        let nodes: Vec<Value> = self
            .nodes()?
            .iter()
            .map(|n| {
                json!({
                    "id": n.id().as_str(), "role": n.plan().role().as_str(), "objective": n.plan().objective(),
                    "dependencies": n.plan().dependencies(), "status": n.status(), "attempts": n.attempts(),
                    "error": n.error(),
                    "result": n.result().map(|r| json!({
                        "summary": r.summary(), "complete": r.is_complete(), "verdict": r.verdict(),
                        "findings": r.findings().len(), "failed_checks": r.failed_checks().map(|c| c.name()).collect::<Vec<_>>(),
                    })),
                })
            })
            .collect();
        let reports: Vec<Value> = ReportStore::list(&*self.store, self.at()).map_err(port)?.iter().map(report_json).collect();
        let pending: Vec<Value> = QuestionRepo::list(&*self.store, self.at())
            .map_err(port)?
            .iter()
            .filter(|q| q.is_pending())
            .map(|q| json!({"id": q.id().as_str(), "from": q.from(), "text": q.text(), "options": q.options()}))
            .collect();
        let ctx = json!({
            "task_id": task.id().as_str(), "title": task.title(), "goal": task.goal(), "state": task.state().as_str(),
            "revision": task.revision(), "replans": task.replans(), "review_cycle": task.review_cycle(),
            "plan": task.plan(), "verification": task.plan().map(|p| p.verification()),
            "nodes": nodes, "reports": reports, "pending_questions": pending,
            "answer": task.answer(), "failure": task.failure(),
        });
        Ok(ToolOutput::text(format!(
            "Task {} is {} (revision {}); {} node(s), {} report(s), {} pending question(s).",
            task.id(), task.state().as_str(), task.revision(), ctx["nodes"].as_array().map_or(0, Vec::len),
            ctx["reports"].as_array().map_or(0, Vec::len), ctx["pending_questions"].as_array().map_or(0, Vec::len)
        ))
        .with_structured(ctx))
    }
}

pub(super) fn report_json(m: &ReportMeta) -> Value {
    json!({"id": m.id().as_str(), "node": m.node().map(|n| n.as_str()), "title": m.title(), "summary": m.summary(), "created_at": m.created_at()})
}

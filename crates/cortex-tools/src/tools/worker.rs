//! Worker result submission.
use super::*;

impl<S: Ports> CortexTools<S> {
    pub(super) fn result_submit(&self, ch: &Channel, a: &Value) -> R {
        let node = self.node_of(ch)?;
        let mut v = a.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("request_key");
        }
        let result = WorkerResult::from_value(&v).map_err(dom)?;
        let id = node.id().clone();
        if str_arg(a, "assignment_outcome") == Some("failed") {
            let detail = a.pointer("/blocker/detail").and_then(Value::as_str).unwrap_or("no detail");
            let msg = format!("{} (blocker: {detail})", result.summary());
            let (n, _) = self.update_node(&id, |n| n.fail(msg.clone()))?;
            return Ok(ToolOutput::text("Assignment recorded as failed. End your turn.").with_structured(json!({"node": id.as_str(), "status": n.status()})));
        }
        if ch.stage() == "review" && result.verdict().is_none() {
            return Err(refused("verdict_required", "a review result needs `verdict` (APPROVE|REQUEST_CHANGES|BLOCK|INCOMPLETE) and `findings`"));
        }
        let (n, _) = self.update_node(&id, |n| n.complete(result.clone()))?;
        let title = result.report_title().map_or_else(|| format!("Report {}", id.plan_id()), str::to_string);
        let (meta, ev) = ReportMeta::publish(Some(id.clone()), title, result.summary()).map_err(dom)?;
        ReportStore::publish(&*self.store, self.at(), &meta, result.report()).map_err(port)?;
        self.log(&ev)?;
        Ok(ToolOutput::text("Result recorded. End your turn.")
            .with_structured(json!({"node": id.as_str(), "status": n.status(), "report_id": meta.id().as_str()})))
    }
}

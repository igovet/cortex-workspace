//! Reconciliation phase: the coordinator compares the results with the goal and submits the synthesis.
use super::*;

impl Orchestrator {
    pub(super) async fn reconciling(&self, task: &Task) -> AppResult<()> {
        let nodes = self.nodes()?;
        let results: Vec<String> = nodes
            .iter()
            .filter(|n| n.status() == NodeStatus::Completed && n.kind() != NodeKind::Review)
            .map(|n| format!("- {}: {}", n.plan().id(), n.result().map(|r| r.summary()).unwrap_or("")))
            .collect();
        let review: Vec<String> = nodes
            .iter()
            .filter(|n| n.kind() == NodeKind::Review)
            .filter_map(|n| n.result())
            .map(|r| format!("- verdict {:?}: {}", r.verdict(), r.summary()))
            .collect();
        let checks: Vec<String> = task
            .verification()
            .iter()
            .map(|c| format!("- {}: {:?}{}", c.name(), c.outcome(), c.blocker().map(|b| format!(" ({b})")).unwrap_or_default()))
            .collect();
        let prompt = format!(
            "Task goal:\n{}{}\n\nStage: reconciliation. All work is finished.\nWorker results:\n{}\nReviews:\n{}\nVerification checks:\n{}\n\nCompare the results with the goal and call `synthesis_submit` with the final answer (list anything not verified). Do not stop before calling it.\n\n{}",
            task.goal(),
            self.inbox_text(),
            results.join("\n"),
            review.join("\n"),
            checks.join("\n"),
            self.language_directive()
        );
        self.coordinator_with_nudges(prompt, "reconciliation", &|t| t.state() == TaskState::Reconciling, "calling synthesis_submit").await
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    // ---- characterization tests (coverage audit): this phase had none

    #[tokio::test]
    async fn characterizes_reconciliation_prompt_lists_results_reviews_and_checks() {
        let r = setup("Build the thing", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"verification":[["true"],["false"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => {
                        assert!(c.prompt.contains("Task goal:\nBuild the thing"), "{}", c.prompt);
                        assert!(c.prompt.contains("Worker results:\n- a: done"), "{}", c.prompt);
                        assert!(c.prompt.contains("Reviews:\n- verdict Some(Approve): reviewed"), "{}", c.prompt);
                        assert!(c.prompt.contains("- true: Passed") && c.prompt.contains("- false: Failed (exit status 1)"), "{}", c.prompt);
                        assert!(c.prompt.contains("`synthesis_submit`") && c.prompt.contains("Owner-selected response language"), "{}", c.prompt);
                        c.synthesis()
                    }
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed, "{:?}", r.task().failure());
    }

    #[tokio::test]
    async fn characterizes_coordinator_that_never_synthesizes_is_nudged_once_then_the_task_fails() {
        let r = setup("g", |c: &Ctx| {
            if c.is_coordinator() {
                if c.task().state() == TaskState::Planning {
                    c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}));
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert_eq!(t.failure(), Some("coordinator ended its turn without calling synthesis_submit"));
        let prompts = r.rt.prompts.lock().unwrap();
        let recon: Vec<&String> = prompts.iter().map(|(_, p)| p).filter(|p| p.contains("reconciliation")).collect();
        assert_eq!(recon.len(), 2, "one turn plus one nudge");
        assert!(recon[1].contains("ended without calling synthesis_submit"));
    }
}

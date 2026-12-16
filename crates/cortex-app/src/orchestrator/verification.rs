//! Verification phase: the runtime runs the plan's verification argv in the project root and records the checks.
use super::*;
use crate::error::AppError;
use std::path::Path;

impl Orchestrator {
    pub(super) async fn verifying(&self, task: &Task) -> AppResult<()> {
        let project = ProjectRepo::get(&*self.store, &self.at.project)?.ok_or_else(|| AppError::NotFound("project".into()))?;
        let commands: Vec<Vec<String>> = task.plan().map(|p| p.verification().to_vec()).unwrap_or_default();
        let mut checks = vec![];
        for argv in &commands {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            checks.push(self.run_check(argv, project.root()).await);
        }
        let t = self.tx(&mut |t| t.record_verification(checks.clone()))?;
        if t.verification_passed() {
            self.tx(&mut |t| t.begin_reconcile())?;
        } else if t.may_fix_verification() {
            let failed: Vec<String> = t
                .verification()
                .iter()
                .filter(|c| c.outcome() == CheckOutcome::Failed)
                .map(|c| format!("- `{}`: {} {}", c.command().map(|c| c.join(" ")).unwrap_or_else(|| c.name().into()), c.blocker().unwrap_or(""), c.extra().get("output_tail").and_then(|v| v.as_str()).unwrap_or("")))
                .collect();
            let prompt = format!(
                "Stage: verification. The runtime ran the planned verification and these checks failed:\n{}\n\nFix this: request a replan with `replan_request`, or submit `verification_submit` with the corrected commands, then end the turn.\n\n{}",
                failed.join("\n"),
                self.language_directive()
            );
            self.coordinator_turn(&prompt).await?;
        } else {
            self.note("verification still failing after the fix budget; reconciling with unverified items");
            self.tx(&mut |t| t.begin_reconcile())?;
        }
        Ok(())
    }

    pub(super) async fn run_check(&self, argv: &[String], root: &Path) -> Check {
        let name = argv.join(" ");
        let (outcome, blocker, extra) = match argv.split_first() {
            None => ("failed", Some("empty command".to_string()), json!({})),
            Some((exe, args)) => {
                let mut cmd = tokio::process::Command::new(exe);
                cmd.args(args).current_dir(root).stdin(std::process::Stdio::null()).kill_on_drop(true);
                match tokio::time::timeout(self.cfg.verification_timeout, cmd.output()).await {
                    Err(_) => ("failed", Some("timeout".to_string()), json!({})),
                    Ok(Err(e)) => ("failed", Some(format!("cannot run: {e}")), json!({})),
                    Ok(Ok(out)) => {
                        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                        text.push_str(&String::from_utf8_lossy(&out.stderr));
                        let n = text.chars().count();
                        let tail: String = text.chars().skip(n.saturating_sub(2000)).collect();
                        (
                            if out.status.success() { "passed" } else { "failed" },
                            (!out.status.success()).then(|| format!("exit status {}", out.status.code().map_or("signal".into(), |c| c.to_string()))),
                            json!({"exit_code": out.status.code(), "output_tail": tail}),
                        )
                    }
                }
            }
        };
        let mut v = json!({"name": name, "outcome": outcome, "command": argv});
        if let Some(b) = blocker {
            v["blocker"] = json!(b);
        }
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        serde_json::from_value(v).expect("check json is well-formed")
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    #[tokio::test]
    async fn failing_verification_gets_two_fix_turns_then_reconciles() {
        let fixes = Arc::new(AtomicUsize::new(0));
        let f = fixes.clone();
        let r = setup("Build", move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"verification":[["false"],["true"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Verifying => {
                        assert!(c.prompt.contains("`false`"), "{}", c.prompt);
                        f.fetch_add(1, Ordering::SeqCst);
                    }
                    TaskState::Reconciling => {
                        assert!(c.prompt.contains("Failed"), "{}", c.prompt);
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
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(fixes.load(Ordering::SeqCst), 2);
        assert_eq!(t.verification_runs(), 3);
        assert!(!t.verification_passed());
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert_eq!(view.verification.len(), 2);
        assert_eq!(view.verification[0].outcome, "failed");
        assert_eq!(view.verification[1].outcome, "passed");
    }

    #[tokio::test]
    async fn verification_fix_by_replan_returns_to_planning() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning if c.task().replans() == 0 => {
                        c.plan(json!({"verification":[["false"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}))
                    }
                    TaskState::Planning => c.plan(json!({"verification":[["true"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Verifying => {
                        TaskRepo::update(&**c.store, &c.at, &mut |t| t.request_replan().map(|_| ())).unwrap();
                    }
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.replans(), 1);
        assert!(t.verification_passed());
    }

}

//! Planning phase: coordinator turns until a plan, an answer or a question exists.
use super::*;

impl Orchestrator {
    pub(super) fn inbox_text(&self) -> String {
        let msgs = EventLog::take_inbox(&*self.store, &self.at).unwrap_or_default();
        if msgs.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = msgs.iter().map(|m| format!("- [{}] {}", m.from, m.text)).collect();
        format!("\n\nMessages from the owner since your last turn:\n{}", lines.join("\n"))
    }

    pub(super) fn failure_context(&self) -> String {
        let failed: Vec<String> = self
            .nodes()
            .unwrap_or_default()
            .iter()
            .filter(|n| n.status() == NodeStatus::Failed)
            .map(|n| format!("- {} ({}): {}", n.plan().id(), n.plan().objective(), n.error().unwrap_or("failed")))
            .collect();
        if failed.is_empty() {
            String::new()
        } else {
            format!("\n\nThe previous plan had failed assignments:\n{}\nCompleted assignments keep their results; revise the plan accordingly.", failed.join("\n"))
        }
    }

    pub(super) async fn planning(&self, task: &Task) -> AppResult<()> {
        if task.replans() > MAX_REPLANS {
            self.fail_task("replan limit exceeded");
            return Ok(());
        }
        let prompt = format!(
            "Task goal (revision {}):\n{}{}{}\n\nStage: planning. Plan the work with `plan_submit` (then end the turn), answer directly with `answer_submit`, or ask the owner with `ask_question` and end the turn.\n\n{}",
            task.revision(),
            task.goal(),
            self.inbox_text(),
            self.failure_context(),
            self.language_directive()
        );
        self.coordinator_with_nudges(prompt, "planning", &|t| t.state() == TaskState::Planning, "submitting a plan, answer or question").await?;
        Ok(())
    }

    /// Runs the coordinator turn and, while `stuck(task)` still holds, up to `max_nudges` nudge turns; then fails the task.
    pub(super) async fn coordinator_with_nudges(&self, first: String, stage: &str, stuck: &(dyn Fn(&Task) -> bool + Sync), wanted: &str) -> AppResult<()> {
        let mut prompt = first;
        for attempt in 0..=self.cfg.max_nudges {
            self.coordinator_turn(&prompt).await?;
            if self.cancel.is_cancelled() || !stuck(&self.task()?) {
                return Ok(());
            }
            prompt = format!("Stage: {stage}. Your turn ended without {wanted}. Do it now with the Cortex tools, then end the turn.");
            if attempt == self.cfg.max_nudges {
                break;
            }
        }
        self.fail_task(&format!("coordinator ended its turn without {wanted}"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    #[tokio::test]
    async fn node_failing_twice_triggers_a_replan_and_then_succeeds() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning if c.task().replans() == 0 => {
                        c.plan(json!({"tasks":[{"id":"bad","role":"general","objective":"x","scope":["a/"]}]}))
                    }
                    TaskState::Planning => {
                        assert!(c.prompt.contains("failed assignments") && c.prompt.contains("bad"), "{}", c.prompt);
                        c.plan(json!({"tasks":[{"id":"good","role":"general","objective":"y","scope":["b/"]}]}))
                    }
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.node().as_deref() == Some("good") {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.replans(), 1);
        assert_eq!(r.node("bad").status(), NodeStatus::Failed);
        assert_eq!(r.node("bad").attempts(), 2);
    }

    #[tokio::test]
    async fn direct_answer_completes_without_workers() {
        let r = setup("What is 2+2?", |c: &Ctx| c.answer("4"));
        r.run().await;
        let t = r.task();
        assert_eq!((t.state(), t.answer()), (TaskState::Completed, Some("4")));
        assert!(r.nodes().is_empty());
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert_eq!(view.answer.as_deref(), Some("4"));
    }

    #[tokio::test]
    async fn silent_coordinator_is_nudged_once_then_the_task_fails() {
        let r = setup("x", |_c: &Ctx| {});
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert!(t.failure().unwrap().contains("without"));
        let prompts = r.rt.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "one turn plus one nudge");
        assert!(prompts[1].1.contains("ended without"));
    }

    #[tokio::test]
    async fn coordinator_question_waits_for_the_owner_and_the_answer_reaches_the_next_prompt() {
        let r = setup("Pick a db", |c: &Ctx| {
            if c.turn == 1 {
                c.ask("Postgres or sqlite?");
            } else {
                assert!(c.prompt.contains("Owner answer to your question \"Postgres or sqlite?\": sqlite"), "{}", c.prompt);
                c.answer("use sqlite");
            }
        });
        let svc = TaskService::new(r.fx.store.clone());
        let at = r.at.clone();
        let driver = tokio::spawn(r.orch.clone().run());
        // wait for WaitingUser with a pending question
        let view = loop {
            let v = svc.view(&at).unwrap();
            if v.state == "waiting_user" && v.pending_question.is_some() {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(view.pending_question.unwrap().text, "Postgres or sqlite?");
        assert_eq!(r.rt.prompts.lock().unwrap().len(), 1, "driver is paused, not nudging");
        assert!(matches!(svc.send_message(&at, "sqlite").unwrap(), crate::services::SendOutcome::Answered(_)));
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().answer(), Some("use sqlite"));
    }


    // ---- characterization tests (coverage audit)

    #[tokio::test]
    async fn characterizes_planning_prompt_carries_goal_revision_language_and_the_tool_hint() {
        let r = setup("Ship the feature", |c: &Ctx| {
            assert!(c.prompt.contains("Task goal (revision 0):\nShip the feature"), "{}", c.prompt);
            assert!(c.prompt.contains("Stage: planning") && c.prompt.contains("`plan_submit`"), "{}", c.prompt);
            assert!(c.prompt.contains("Owner-selected response language: ru"), "{}", c.prompt);
            assert!(!c.prompt.contains("Messages from the owner"), "no inbox on the first turn");
            c.answer("done");
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
    }

    #[tokio::test]
    async fn characterizes_follow_up_message_reaches_the_coordinator_exactly_once() {
        let r = setup("g", |c: &Ctx| {
            if c.task().revision() == 0 {
                c.answer("first");
            } else {
                assert!(c.prompt.contains("Task goal (revision 1)"), "{}", c.prompt);
                assert!(c.prompt.contains("Messages from the owner since your last turn:\n- [owner] also handle windows"), "{}", c.prompt);
                c.answer("second");
            }
        });
        r.run().await;
        let svc = TaskService::new(r.fx.store.clone());
        assert_eq!(svc.send_message(&r.at, "also handle windows").unwrap(), crate::services::SendOutcome::Restarted);
        r.run().await;
        assert_eq!(r.task().answer(), Some("second"));
        assert!(EventLog::take_inbox(&*r.fx.store, &r.at).unwrap().is_empty(), "the inbox was consumed by the prompt");
    }

    #[tokio::test]
    async fn characterizes_replan_limit_fails_the_task() {
        let r = setup("g", |_c: &Ctx| panic!("the coordinator must not be asked once the replan limit is exceeded"));
        for _ in 0..=MAX_REPLANS {
            TaskRepo::update(&*r.fx.store, &r.at, &mut |t| {
                let plan = Plan::from_value(&json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})).unwrap();
                t.accept_plan(plan)?;
                t.request_replan().map(|_| ())
            })
            .unwrap();
        }
        assert!(r.task().replans() > MAX_REPLANS);
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert_eq!(t.failure(), Some("replan limit exceeded"));
    }

    #[tokio::test]
    async fn characterizes_stop_while_the_coordinator_is_thinking_cancels_the_engine_turn() {
        let r = setup("g", |c: &Ctx| c.answer("never"));
        *r.rt.coordinator_delay.lock().unwrap() = Duration::from_secs(30);
        let svc = TaskService::new(r.fx.store.clone());
        let driver = tokio::spawn(r.orch.clone().run());
        while r.rt.prompts.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.cancel.cancel();
        svc.stop(&r.at).unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().state(), TaskState::Cancelled);
        assert!(r.task().answer().is_none());
        assert!(r.rt.cancels.load(Ordering::SeqCst) >= 1);
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), 1, "the coordinator session is closed");
    }

    #[tokio::test]
    async fn characterizes_stop_while_waiting_for_the_owner_ends_the_driver() {
        let r = setup("g", |c: &Ctx| c.ask("which?"));
        let svc = TaskService::new(r.fx.store.clone());
        let driver = tokio::spawn(r.orch.clone().run());
        while svc.get(&r.at).unwrap().state() != TaskState::WaitingUser {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.cancel.cancel();
        svc.stop(&r.at).unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().state(), TaskState::Cancelled);
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), r.rt.opened.lock().unwrap().len());
    }
}

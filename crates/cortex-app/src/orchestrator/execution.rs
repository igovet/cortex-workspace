//! Execution phase: schedules ready nodes onto worker sessions and settles their outcomes.
use super::*;
use crate::brief::{build_brief, render_prompt, BriefInput, Predecessor};
use crate::composer::WORKER_LANGUAGE_DIRECTIVE;
use crate::error::AppError;
use crate::services::worker_session_id;
use tokio::task::JoinSet;

impl Orchestrator {
    /// Nodes of the current execution stage (rule: `cortex_domain::active_nodes`).
    pub(super) fn active_nodes(&self, task: &Task) -> AppResult<Vec<Node>> {
        Ok(active_nodes(task, self.nodes()?))
    }

    pub(super) async fn executing(self: &Arc<Self>, task: &Task) -> AppResult<()> {
        if task.plan().is_none() {
            self.fail_task("executing without a plan");
            return Ok(());
        }
        if !self.plan_has_nodes(task)? {
            return Ok(());
        }
        // Nodes left Running by a previous app run have no session any more.
        for n in self.active_nodes(task)? {
            if n.status() == NodeStatus::Running && !self.has_live_node(n.id()) {
                self.node_tx(n.id(), &mut |n| {
                    n.reset_for_retry()?;
                    Ok(DomainEvent::note(format!("node {} restarted after interruption", n.id())))
                })?;
            }
        }
        let mut set: JoinSet<()> = JoinSet::new();
        loop {
            if self.cancel.is_cancelled() {
                // Workers see the cancellation in their own turn, cancel the engine and close their sessions.
                while set.join_next().await.is_some() {}
                return Ok(());
            }
            let task = self.task()?;
            if !matches!(task.state(), TaskState::Executing | TaskState::WaitingUser) {
                set.abort_all();
                return Ok(());
            }
            let mut nodes = self.active_nodes(&task)?;
            for id in blocked_nodes(&nodes) {
                self.node_tx(&id, &mut |n| n.fail("a dependency failed"))?;
            }
            nodes = self.active_nodes(&task)?;
            let done = nodes.iter().all(|n| matches!(n.status(), NodeStatus::Completed | NodeStatus::Failed));
            if done && set.is_empty() {
                if task.state() != TaskState::Executing {
                    self.sleep_or_cancel(self.cfg.poll).await;
                    continue;
                }
                if nodes.is_empty() {
                    self.fail_task("plan has no executable nodes");
                } else if nodes.iter().any(|n| n.status() == NodeStatus::Failed) {
                    self.handle_failures(&task, &nodes)?;
                } else {
                    self.tx(&mut |t| t.begin_review())?;
                }
                return Ok(());
            }
            if task.state() == TaskState::Executing {
                let limit = task.plan().map(Plan::parallel_limit).unwrap_or(1);
                for id in ready_nodes(&nodes, limit) {
                    if self.start_node(&id, &task)? {
                        let this = self.clone();
                        set.spawn(async move { this.run_node(id).await });
                    }
                }
            }
            tokio::select! {
                _ = set.join_next(), if !set.is_empty() => {}
                _ = tokio::time::sleep(self.cfg.poll) => {}
                _ = self.cancel.cancelled() => {}
            }
        }
    }

    /// The `plan_submit` tool owns node creation. A plan without its nodes is a bug somewhere else:
    /// fail the task with a clear reason instead of hiding it by creating nodes here.
    pub(super) fn plan_has_nodes(&self, task: &Task) -> AppResult<bool> {
        let Some(plan) = task.plan() else { return Ok(false) };
        let stored = self.nodes()?;
        let missing: Vec<&str> =
            plan.tasks().iter().map(|p| p.id()).filter(|id| !stored.iter().any(|n| n.kind() == NodeKind::Execution && n.plan().id() == *id)).collect();
        if missing.is_empty() {
            return Ok(true);
        }
        self.fail_task(&format!("plan accepted without nodes for: {} (plan_submit must create them)", missing.join(", ")));
        Ok(false)
    }

    pub(super) fn has_live_node(&self, id: &NodeId) -> bool {
        let prefix = format!("{id}-a");
        self.live.lock().unwrap().iter().any(|l| l.transcript.starts_with(&prefix))
    }

    pub(super) fn handle_failures(&self, task: &Task, nodes: &[Node]) -> AppResult<()> {
        let failed: Vec<String> = nodes.iter().filter(|n| n.status() == NodeStatus::Failed).map(|n| n.plan().id().to_string()).collect();
        if task.can_replan() {
            self.note(format!("assignments failed ({}); asking the coordinator to replan", failed.join(", ")));
            self.tx(&mut |t| t.request_replan())?;
        } else {
            self.fail_task(&format!("assignments failed: {}", failed.join(", ")));
        }
        Ok(())
    }

    /// Resolves the route and marks the node running. `false` when the node could not start.
    pub(super) fn start_node(&self, id: &NodeId, task: &Task) -> AppResult<bool> {
        let node = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
        let avoid = if node.kind() == NodeKind::Review { self.author_routes()? } else { node.tried_routes().to_vec() };
        match self.settings.node_route(node.plan(), avoid, self.unusable.routes(), task.goal()) {
            Ok((route, reused)) => {
                if reused {
                    self.note(format!("node {id}: no alternative route; reusing an avoided one"));
                }
                self.node_tx(id, &mut |n| n.start(route.clone()))?;
                Ok(true)
            }
            Err(e) => {
                self.node_tx(id, &mut |n| n.fail(format!("no route: {e}")))?;
                Ok(false)
            }
        }
    }

    pub(super) fn author_routes(&self) -> AppResult<Vec<Route>> {
        Ok(self
            .nodes()?
            .iter()
            .filter(|n| n.kind() != NodeKind::Review && !n.plan().is_read_only() && n.status() == NodeStatus::Completed)
            .filter_map(|n| n.route().cloned())
            .collect())
    }

    pub(super) fn profile_of(node: &Node) -> String {
        match (node.kind(), node.plan().role()) {
            (NodeKind::Review, _) => "worker-code-reviewer".into(),
            (_, Role::Explorer) => "worker-explorer".into(),
            (_, Role::General) => "worker-general".into(),
        }
    }

    pub(super) fn report_template(&self, profile: &str) -> String {
        let suffix = profile.trim_start_matches("worker-");
        self.resources
            .profiles()
            .ok()
            .and_then(|ps| ps.into_iter().find(|p| p.name.replace('_', "-") == suffix))
            .map(|p| p.report_template)
            .unwrap_or_else(|| "general".into())
    }

    pub(super) fn predecessors(&self, node: &Node, task: &Task) -> Vec<Predecessor> {
        let nodes = self.nodes().unwrap_or_default();
        let reports = ReportStore::list(&*self.store, &self.at).unwrap_or_default();
        let wanted: Vec<&Node> = match node.kind() {
            NodeKind::Execution => nodes.iter().filter(|n| node.plan().dependencies().iter().any(|d| d == n.plan().id())).collect(),
            _ => nodes.iter().filter(|n| n.status() == NodeStatus::Completed && n.kind() != NodeKind::Review && task.plan().is_some()).collect(),
        };
        wanted
            .into_iter()
            .filter_map(|n| {
                Some(Predecessor {
                    node: n.plan().id().into(),
                    role: n.plan().role().as_str().into(),
                    summary: n.result()?.summary().into(),
                    report_ids: reports.iter().filter(|r| r.node() == Some(n.id())).map(|r| r.id().to_string()).collect(),
                })
            })
            .collect()
    }

    /// Drives one node through its worker session. The outcome is left in the store (node status).
    pub(super) async fn run_node(self: Arc<Self>, id: NodeId) {
        if let Err(e) = self.run_node_inner(&id).await {
            self.node_no_result(&id, format!("driver error: {e}"));
        }
    }

    pub(super) async fn run_node_inner(&self, id: &NodeId) -> AppResult<()> {
        let node = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
        let task = self.task()?;
        let mut route = node.route().cloned().ok_or_else(|| AppError::Invalid("node has no route".into()))?;
        let profile = Self::profile_of(&node);
        let stage = if node.kind() == NodeKind::Review { "review" } else { "execution" };
        let competencies: Vec<String> = node.plan().competencies().iter().map(|c| c.as_str().to_string()).collect();
        let transcript = worker_session_id(id, node.attempts());
        let live = loop {
            match self.open(route.clone(), SessionRole::Worker, &profile, stage, Some(id), &competencies, transcript.clone()).await {
                Ok(l) => break l,
                Err(AppError::RouteUnavailable { route: bad, reason }) => {
                    self.skip_route("node route", &bad, &reason);
                    match self.reroute_node(id, &task) {
                        Some(next) => route = next,
                        None => return Ok(()),
                    }
                }
                Err(e) => {
                    self.node_no_result(id, format!("session failed: {e}"));
                    return Ok(());
                }
            }
        };
        let brief = build_brief(&BriefInput {
            assignment_ref: id,
            node: node.plan(),
            profile: &profile,
            stage,
            goal: task.goal(),
            revision: task.revision(),
            deliverable: task.plan().and_then(|p| p.deliverable()),
            outcomes: task.plan().map(|p| p.outcomes().iter().map(|o| format!("{}: {}", o.id, o.statement.clone().unwrap_or_default())).collect()).unwrap_or_default(),
            predecessors: self.predecessors(&node, &task),
            report_template: &self.report_template(&profile),
            owner_notes: vec![],
        });
        let mut prompt = format!("{WORKER_LANGUAGE_DIRECTIVE}\n\n{}", render_prompt(&brief));
        loop {
            let res = self.turn(&live, &prompt).await;
            if self.cancel.is_cancelled() {
                break;
            }
            let cur = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
            if cur.status() != NodeStatus::Running {
                break;
            }
            if let Some(q) = QuestionRepo::list(&*self.store, &self.at)?.into_iter().find(|q| q.is_pending() && *q.from() == QuestionSource::Node(id.clone())) {
                match self.wait_answer(q.id()).await {
                    Some(answer) => {
                        prompt = format!("The owner answered your question \"{}\": {answer}\nContinue the assignment.", q.text());
                        continue;
                    }
                    None => break,
                }
            }
            let reason = match res {
                Ok(stop) => format!("turn ended ({stop:?}) without result_submit"),
                Err(e) => format!("turn failed: {e}"),
            };
            self.node_no_result(id, reason);
            break;
        }
        self.end(&live).await;
        Ok(())
    }

    pub(super) async fn wait_answer(&self, qid: &QuestionId) -> Option<String> {
        loop {
            if self.cancel.is_cancelled() {
                return None;
            }
            match QuestionRepo::get(&*self.store, &self.at, qid) {
                Ok(Some(q)) if !q.is_pending() => return q.answer_text().map(String::from),
                Ok(Some(_)) => {}
                _ => return None,
            }
            if self.task().map(|t| t.state().is_terminal()).unwrap_or(true) {
                return None;
            }
            self.sleep_or_cancel(self.cfg.poll).await;
        }
    }

    /// First miss: retry on another route (back to pending). Second: the node fails.
    pub(super) fn node_no_result(&self, id: &NodeId, reason: String) {
        if self.cancel.is_cancelled() {
            return;
        }
        let _ = self.node_tx(id, &mut |n| {
            if n.status() != NodeStatus::Running {
                return Ok(DomainEvent::note(format!("node {} already settled", n.id())));
            }
            if n.attempts() < 2 {
                n.reset_for_retry()?;
                Ok(DomainEvent::note(format!("node {} gave no result ({reason}); retrying on another route", n.id())))
            } else {
                n.fail(reason.clone())
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    #[tokio::test]
    async fn plan_without_nodes_fails_the_task_with_a_clear_reason() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() && c.task().state() == TaskState::Planning {
                c.plan_without_nodes(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}));
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert!(t.failure().unwrap().contains("without nodes for: a"), "{:?}", t.failure());
        assert!(r.nodes().is_empty(), "the orchestrator does not create plan nodes");
        assert_eq!(r.rt.opened.lock().unwrap().len(), 1, "no worker was started");
    }

    #[tokio::test]
    async fn worker_without_result_is_retried_once_on_a_different_route() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.req.session_id.ends_with("-a2") {
                c.ok_result();
            }
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        let a = r.node("a");
        assert_eq!(a.attempts(), 2);
        assert_eq!(a.tried_routes().len(), 2);
        assert_ne!(a.tried_routes()[0], a.tried_routes()[1], "retry uses another route");
    }

    #[tokio::test]
    async fn worker_question_pauses_that_worker_and_resumes_it_with_the_answer() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.turn == 1 {
                c.ask("Which port?");
            } else {
                assert!(c.prompt.contains("answered your question") && c.prompt.contains("8080"), "{}", c.prompt);
                c.ok_result();
            }
        });
        let svc = TaskService::new(r.fx.store.clone());
        let at = r.at.clone();
        let driver = tokio::spawn(r.orch.clone().run());
        let q = loop {
            if let Some(q) = svc.view(&at).unwrap().pending_question {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::WaitingUser);
        assert_eq!(r.node("a").status(), NodeStatus::Running, "worker is held, not failed or retried");
        svc.answer_question(&at, &QuestionId::parse(q.id).unwrap(), "8080").unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(r.node("a").attempts(), 1, "same session continued");
    }

    #[tokio::test]
    async fn stop_cancels_running_sessions_and_the_task() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                if c.task().state() == TaskState::Planning {
                    c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}));
                }
            } else {
                c.ok_result();
            }
        });
        *r.rt.delay.lock().unwrap() = Duration::from_secs(30);
        let svc = TaskService::new(r.fx.store.clone());
        let driver = tokio::spawn(r.orch.clone().run());
        while r.rt.prompts.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.cancel.cancel();
        svc.stop(&r.at).unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().state(), TaskState::Cancelled);
        assert!(r.rt.cancels.load(Ordering::SeqCst) >= 1, "engine turn cancelled");
        assert_eq!(r.node("a").status(), NodeStatus::Failed);
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), r.rt.opened.lock().unwrap().len());
    }

    #[tokio::test]
    async fn resumed_driver_restarts_interrupted_running_nodes() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                if c.task().state() == TaskState::Reconciling {
                    c.synthesis();
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        // simulate a crash: plan accepted, node left running with no session
        let plan = Plan::from_value(&json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})).unwrap();
        TaskRepo::update(&*r.fx.store, &r.at, &mut |t| t.accept_plan(plan.clone()).map(|_| ())).unwrap();
        let mut n = nodes_from_plan(&plan).unwrap().remove(0);
        n.start(Route::new("claude-agent-acp", "opus", cortex_domain::Effort::Low).unwrap()).unwrap();
        NodeRepo::put(&*r.fx.store, &r.at, &n).unwrap();
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        assert_eq!(r.node("a").attempts(), 2);
    }


    // ---- characterization tests (coverage audit)

    #[tokio::test]
    async fn characterizes_worker_brief_carries_goal_scope_dependencies_and_predecessor_results() {
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let r = setup("Build the thing", move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(two_step_plan(1, json!([]))),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                s.lock().unwrap().push(("review".to_string(), c.prompt.to_string()));
                c.review("APPROVE", vec![]);
            } else {
                let id = c.node().unwrap();
                s.lock().unwrap().push((id.clone(), c.prompt.to_string()));
                c.result(json!({"summary": format!("summary of {id}"), "report":"# r"}));
                let (meta, _) = ReportMeta::publish(c.channel.node().cloned(), format!("report {id}"), "s").unwrap();
                ReportStore::publish(&**c.store, &c.at, &meta, "# r").unwrap();
            }
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed, "{:?}", r.task().failure());
        let seen = seen.lock().unwrap().clone();
        let brief = |who: &str| -> Value {
            let text = &seen.iter().find(|(id, _)| id == who).unwrap().1;
            let json_start = text.find('{').unwrap();
            serde_json::from_str(&text[json_start..]).unwrap()
        };
        let a = brief("a");
        assert_eq!(a["assignment_ref"], "n_a");
        assert_eq!(a["objective"], "do a");
        assert_eq!(a["scope"], json!(["a/"]));
        assert_eq!(a["competencies"], json!(["backend"]));
        assert_eq!(a["coordinator_context"]["task_goal"], "Build the thing");
        assert_eq!(a["predecessor_digest"], json!([]), "no dependencies, no digest");
        assert!(seen.iter().find(|(id, _)| id == "a").unwrap().1.starts_with("Worker communication language: English"));
        let c = brief("c");
        let digest = c["predecessor_digest"].as_array().unwrap();
        let mut nodes: Vec<&str> = digest.iter().map(|d| d["node"].as_str().unwrap()).collect();
        nodes.sort();
        assert_eq!(nodes, ["a", "b"], "exactly the declared dependencies");
        assert!(digest.iter().all(|d| d["summary"].as_str().unwrap().starts_with("summary of ")));
        assert!(digest.iter().all(|d| d["report_ids"].as_array().unwrap().len() == 1), "each predecessor's published report is listed");
        assert_eq!(c["predecessor_reports"].as_array().unwrap().len(), 2);
        // the reviewer sees every completed author node
        let rv = brief("review");
        assert_eq!(rv["stage"], "review");
        assert_eq!(rv["predecessor_digest"].as_array().unwrap().len(), 3);
        assert_eq!(rv["read_only"], true);
    }

    #[tokio::test]
    async fn characterizes_a_dependency_that_fails_blocks_its_dependents_and_triggers_a_replan_request() {
        let r = setup("g", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning if c.task().replans() == 0 => c.plan(json!({"tasks":[
                        {"id":"a","role":"general","objective":"x","scope":["a/"]},
                        {"id":"b","role":"general","objective":"y","dependencies":["a"],"scope":["b/"]}]})),
                    TaskState::Planning => c.answer("gave up"),
                    _ => {}
                }
            }
            // workers never report
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        assert_eq!(r.task().replans(), 1);
        let b = r.node("b");
        assert_eq!((b.status(), b.error()), (NodeStatus::Failed, Some("a dependency failed")));
        assert_eq!(b.attempts(), 0, "a blocked node never starts");
    }

    #[tokio::test]
    async fn characterizes_failed_nodes_fail_the_task_when_no_replan_budget_is_left() {
        let r = setup("g", |_c: &Ctx| {});
        let plan = Plan::from_value(&json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})).unwrap();
        TaskRepo::update(&*r.fx.store, &r.at, &mut |t| {
            for _ in 0..MAX_REPLANS {
                t.accept_plan(plan.clone())?;
                t.request_replan()?;
            }
            t.accept_plan(plan.clone()).map(|_| ())
        })
        .unwrap();
        for n in nodes_from_plan(&plan).unwrap() {
            let mut n = n;
            n.fail("broke").unwrap();
            NodeRepo::put(&*r.fx.store, &r.at, &n).unwrap();
        }
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert_eq!(t.failure(), Some("assignments failed: a"));
    }
}

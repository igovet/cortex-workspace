//! Route fallback: a route the engine cannot open (`RouteUnavailable`) is remembered and skipped; the
//! coordinator moves on to its next candidate, a worker/reviewer is re-routed without spending an attempt.
use super::*;
use crate::error::AppError;

impl Orchestrator {
    /// Remembers `route` as unusable (for the whole `App`) and records a feed note.
    pub(super) fn skip_route(&self, what: &str, route: &Route, reason: &str) {
        self.unusable.mark(route, reason);
        self.note(format!("{what} {} skipped: unavailable ({reason})", route.key()));
    }

    /// Opens the coordinator session on the first candidate the engines can open.
    pub(super) async fn open_coordinator(&self) -> AppResult<Arc<Live>> {
        let candidates = self.settings.coordinator_candidates()?;
        if candidates.is_empty() {
            return Err(RouteError::NoCoordinator.into());
        }
        let mut tried: Vec<String> = vec![];
        for route in candidates {
            if let Some(reason) = self.unusable.reason(&route) {
                self.note(format!("coordinator route {} skipped: previously unavailable ({reason})", route.key()));
                tried.push(format!("{} ({reason})", route.key()));
                continue;
            }
            let opened = self.open(route, SessionRole::Coordinator, "orchestrator", "planning", None, &[], crate::services::COORDINATOR_SESSION.into()).await;
            match opened {
                Ok(live) => return Ok(live),
                Err(AppError::RouteUnavailable { route, reason }) => {
                    self.skip_route("coordinator route", &route, &reason);
                    tried.push(format!("{} ({reason})", route.key()));
                }
                Err(e) => return Err(e),
            }
        }
        Err(AppError::Runtime(format!("no usable coordinator route; tried: {}", tried.join("; "))))
    }

    /// A worker/reviewer could not open `route`: picks another route for the running node without
    /// spending an attempt. When none remains the node fails with the list of tried routes.
    pub(super) fn reroute_node(&self, id: &NodeId, task: &Task) -> Option<Route> {
        let node = NodeRepo::get(&*self.store, &self.at, id).ok().flatten()?;
        let mut avoid = if node.kind() == NodeKind::Review { self.author_routes().unwrap_or_default() } else { vec![] };
        avoid.extend(node.tried_routes().iter().cloned());
        match self.settings.node_route(node.plan(), avoid, self.unusable.routes(), task.goal()) {
            Ok((route, _)) => {
                let next = route.clone();
                self.node_tx(id, &mut |n| n.reroute(next.clone())).ok()?;
                Some(route)
            }
            Err(e) => {
                let tried: Vec<String> = node
                    .tried_routes()
                    .iter()
                    .map(|r| format!("{} ({})", r.key(), self.unusable.reason(r).unwrap_or_else(|| "tried earlier".into())))
                    .collect();
                let reason = format!("route unavailable and no alternative remains ({e}); tried: {}", tried.join("; "));
                let _ = self.node_tx(id, &mut |n| n.fail(reason.clone()));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    fn notes(r: &Run) -> Vec<String> {
        EventLog::read(&*r.fx.store, &r.at)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                DomainEvent::Note { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }
    fn keys(v: &[SessionRequest]) -> Vec<String> {
        v.iter().map(|r| r.route.key()).collect()
    }
    fn one_node_script(c: &Ctx) {
        if c.is_coordinator() {
            match c.task().state() {
                TaskState::Planning if c.task().replans() == 0 => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                TaskState::Planning => c.answer("gave up"),
                TaskState::Reconciling => c.synthesis(),
                _ => {}
            }
        } else if c.req.stage == "review" {
            c.review("APPROVE", vec![]);
        } else {
            c.ok_result();
        }
    }

    #[tokio::test]
    async fn coordinator_falls_back_to_the_next_candidate_and_notes_the_skipped_route() {
        let r = setup("Q", |c: &Ctx| c.answer("ok"));
        r.rt.reject_when(|req| (req.route.key() == "claude-agent-acp/opus").then(|| "model=opus not offered".to_string()));
        r.run().await;
        let t = r.task();
        assert_eq!((t.state(), t.answer()), (TaskState::Completed, Some("ok")), "{:?}", t.failure());
        assert_eq!(keys(&r.rt.attempted.lock().unwrap()), vec!["claude-agent-acp/opus", "codex-acp/gpt-6.2-astra"]);
        assert_eq!(keys(&r.rt.opened.lock().unwrap()), vec!["codex-acp/gpt-6.2-astra"]);
        let n = notes(&r);
        assert!(n.iter().any(|t| t.contains("claude-agent-acp/opus") && t.contains("model=opus not offered") && t.contains("skipped")), "{n:?}");
    }

    #[tokio::test]
    async fn all_coordinator_candidates_unavailable_fails_the_task_listing_every_tried_route() {
        let r = setup("Q", |c: &Ctx| c.answer("never"));
        r.rt.reject_when(|req| Some(format!("cannot open {}", req.route.model())));
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        let f = t.failure().unwrap();
        for key in ["claude-agent-acp/opus", "codex-acp/gpt-6.2-astra", "codex-acp/gpt-6.2-sol", "claude-agent-acp/sonnet"] {
            assert!(f.contains(key), "{f}");
        }
        assert!(f.contains("cannot open opus") && f.contains("no usable coordinator route"), "{f}");
        assert_eq!(r.rt.attempted.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn worker_falls_back_to_another_route_without_spending_an_attempt() {
        let r = setup("Build", one_node_script);
        let rejected = Arc::new(Mutex::new(None::<String>));
        let rj = rejected.clone();
        r.rt.reject_when(move |req| {
            if req.stage != "execution" {
                return None;
            }
            let mut first = rj.lock().unwrap();
            let key = first.get_or_insert_with(|| req.route.key()).clone();
            (req.route.key() == key).then(|| "model not offered".to_string())
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        let a = r.node("a");
        assert_eq!(a.status(), NodeStatus::Completed);
        assert_eq!(a.attempts(), 1, "an unusable route is not a failed attempt");
        assert_eq!(a.tried_routes().len(), 2);
        let first = rejected.lock().unwrap().clone().unwrap();
        assert_ne!(a.route().unwrap().key(), first);
        assert!(notes(&r).iter().any(|t| t.contains(&first) && t.contains("model not offered")));
    }

    #[tokio::test]
    async fn reviewer_falls_back_to_another_route() {
        let r = setup("Build", one_node_script);
        let done = Arc::new(AtomicUsize::new(0));
        let d = done.clone();
        r.rt.reject_when(move |req| (req.stage == "review" && d.fetch_add(1, Ordering::SeqCst) == 0).then(|| "effort not offered".to_string()));
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        let rev = r.nodes().into_iter().find(|n| n.kind() == NodeKind::Review).unwrap();
        assert_eq!((rev.status(), rev.attempts()), (NodeStatus::Completed, 1));
        assert_eq!(rev.tried_routes().len(), 2);
    }

    #[tokio::test]
    async fn worker_fails_with_a_clear_reason_when_no_route_is_usable() {
        let r = setup("Build", one_node_script);
        r.rt.reject_when(|req| (req.role == SessionRole::Worker).then(|| "engine failed to initialize".to_string()));
        r.run().await;
        let a = r.node("a");
        assert_eq!(a.status(), NodeStatus::Failed);
        let e = a.error().unwrap();
        assert!(e.contains("engine failed to initialize") && e.contains("unavailable"), "{e}");
        assert_eq!(a.attempts(), 1);
        for t in a.tried_routes() {
            assert!(e.contains(&t.key()), "{e}");
        }
    }

    #[tokio::test]
    async fn an_unusable_route_is_remembered_for_later_sessions() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"max_parallel_workers":1,"tasks":[
                        {"id":"a","role":"general","objective":"x","scope":["a/"]},
                        {"id":"b","role":"general","objective":"y","scope":["b/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        let bad = Arc::new(Mutex::new(None::<String>));
        let b = bad.clone();
        r.rt.reject_when(move |req| {
            if req.stage != "execution" {
                return None;
            }
            let key = b.lock().unwrap().get_or_insert_with(|| req.route.key()).clone();
            (req.route.key() == key).then(|| "not offered".to_string())
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed, "{:?}", r.task().failure());
        let bad = bad.lock().unwrap().clone().unwrap();
        let tries = r.rt.attempted.lock().unwrap().iter().filter(|q| q.route.key() == bad).count();
        assert_eq!(tries, 1, "the broken route is tried once, then remembered");
    }
}

//! Engine session lifecycle: open (channel + instructions), turn, end; the coordinator session is reused across turns.
use super::*;
use crate::composer::{compose, coordinator_language_directive, Engine};
use crate::error::AppError;

fn secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

impl Orchestrator {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open(
        &self,
        route: Route,
        role: SessionRole,
        profile: &str,
        stage: &str,
        node: Option<&NodeId>,
        competencies: &[String],
        transcript: String,
    ) -> AppResult<Arc<Live>> {
        let engine = Engine::from_name(route.engine()).ok_or_else(|| AppError::Runtime(format!("unsupported engine `{}`", route.engine())))?;
        let system_prompt = compose(&self.resources, profile, stage, engine, competencies, &self.settings.language()?)
            .map_err(|e| AppError::Runtime(e.to_string()))?;
        let channel = match (role, node) {
            (SessionRole::Coordinator, _) => Channel::coordinator(),
            (SessionRole::Worker, Some(n)) => Channel::worker(profile, stage, n.clone())?,
            (SessionRole::Worker, None) => return Err(AppError::Invalid("worker session needs a node".into())),
        };
        let secret = secret();
        ChannelRepo::create(&*self.store, &self.at, &channel, &secret)?;
        let project = ProjectRepo::get(&*self.store, &self.at.project)?.ok_or_else(|| AppError::NotFound("project".into()))?;
        let req = SessionRequest {
            session_id: format!("{}-{}", self.at.task, transcript),
            route: route.clone(),
            role,
            profile: profile.into(),
            stage: stage.into(),
            system_prompt,
            mcp_env: cortex_tools::mcp_env(&self.cfg.home, &self.at, channel.id(), &secret),
            cwd: project.root().to_path_buf(),
        };
        let opened = tokio::select! {
            r = self.runtime.open_session(req) => r,
            _ = self.cancel.cancelled() => Err(RuntimeError::failed("cancelled")),
        };
        let session = match opened {
            Ok(s) => s,
            Err(e) => {
                let _ = ChannelRepo::revoke(&*self.store, &self.at, channel.id());
                return Err(match e {
                    RuntimeError::RouteUnavailable { route, reason } => AppError::RouteUnavailable { route, reason },
                    other => AppError::Runtime(other.to_string()),
                });
            }
        };
        let live = Arc::new(Live { session: Arc::from(session), transcript, channel: channel.id().clone() });
        self.record(
            &live,
            json!({"kind":"session_open","role": if role == SessionRole::Coordinator {"coordinator"} else {"worker"},
                "node": node.map(|n| n.to_string()), "profile": profile, "stage": stage, "route": route.to_string()}),
        );
        self.live.lock().unwrap().push(live.clone());
        Ok(live)
    }

    pub(super) async fn end(&self, live: &Arc<Live>) {
        live.session.close().await;
        let _ = ChannelRepo::revoke(&*self.store, &self.at, &live.channel);
        self.live.lock().unwrap().retain(|l| !Arc::ptr_eq(l, live));
    }

    /// One turn; records the prompt, every update and the turn end.
    pub(super) async fn turn(&self, live: &Live, text: &str) -> Result<StopReason, String> {
        self.record(live, json!({"kind":"prompt","text":text}));
        let mut sink = |v: Value| self.record(live, json!({"kind":"update","update":v}));
        let fut = live.session.prompt(text, &mut sink);
        tokio::pin!(fut);
        let res = tokio::select! {
            r = &mut fut => r,
            _ = self.cancel.cancelled() => {
                live.session.cancel().await;
                match tokio::time::timeout(Duration::from_secs(5), &mut fut).await {
                    Ok(r) => r,
                    Err(_) => Err(RuntimeError::failed("cancelled")),
                }
            }
        };
        match &res {
            Ok(s) => self.record(live, json!({"kind":"turn_end","stop":format!("{s:?}")})),
            Err(e) => self.record(live, json!({"kind":"turn_end","error":e.to_string()})),
        }
        res.map_err(|e| e.to_string())
    }

    pub(super) async fn coordinator_live(&self) -> AppResult<Arc<Live>> {
        let mut slot = self.coordinator.lock().await;
        if let Some(l) = slot.as_ref() {
            return Ok(l.clone());
        }
        let live = self.open_coordinator().await?;
        *slot = Some(live.clone());
        Ok(live)
    }

    pub(super) async fn coordinator_turn(&self, text: &str) -> AppResult<()> {
        let live = self.coordinator_live().await?;
        if let Err(e) = self.turn(&live, text).await {
            self.note(format!("coordinator turn failed: {e}"));
            // A broken session is not reused.
            if !self.cancel.is_cancelled() {
                self.end(&live).await;
                *self.coordinator.lock().await = None;
            }
        }
        Ok(())
    }

    pub(super) fn language_directive(&self) -> String {
        coordinator_language_directive(&self.settings.language().unwrap_or_else(|_| "en".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    #[tokio::test]
    async fn sessions_get_channels_instructions_and_are_revoked_and_recorded() {
        let order = Arc::new(Mutex::new(vec![]));
        let r = setup("Build", happy(two_step_plan(3, json!([])), order));
        r.run().await;
        let opened = r.rt.opened.lock().unwrap().clone();
        let coord = opened.iter().find(|o| o.role == SessionRole::Coordinator).unwrap();
        assert_eq!(coord.profile, "orchestrator");
        assert!(coord.system_prompt.contains("Runtime no-stop policy"));
        assert_eq!(coord.cwd, std::fs::canonicalize(r.fx.dir.path()).unwrap_or(r.fx.dir.path().to_path_buf()));
        let worker_a = opened.iter().find(|o| o.profile == "worker-general" && o.stage == "execution").unwrap();
        assert!(worker_a.system_prompt.contains("Worker communication language: English"));
        let reviewer = opened.iter().find(|o| o.stage == "review").unwrap();
        assert_eq!(reviewer.profile, "worker-code-reviewer");
        // secrets are 64 hex chars (32 bytes) and revoked after the sessions end
        for o in &opened {
            let secret = &o.mcp_env.iter().find(|(k, _)| k == "CORTEX_CHANNEL_SECRET").unwrap().1;
            assert_eq!(secret.len(), 64);
            let ch = ChannelId::parse(&o.mcp_env.iter().find(|(k, _)| k == "CORTEX_CHANNEL_ID").unwrap().1).unwrap();
            assert!(ChannelRepo::authenticate(&*r.fx.store, &r.at, &ch, secret).unwrap().is_none(), "revoked");
        }
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), opened.len());
        let tr = TranscriptLog::read(&*r.fx.store, &r.at, "coordinator").unwrap();
        assert_eq!(tr[0]["kind"], "session_open");
        assert_eq!(tr[0]["role"], "coordinator");
        assert!(tr.iter().any(|e| e["kind"] == "prompt" && e["text"].as_str().unwrap().contains("Build")));
        assert!(tr.iter().any(|e| e["kind"] == "update" && e["update"]["content"]["text"] == "working"));
        assert!(tr.iter().all(|e| e["at"].is_string()));
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert!(view.messages.iter().any(|m| m.role == "coordinator" && m.text.contains("working")));
        assert_eq!(view.workers.len(), 4, "3 nodes + review");
        assert_eq!(view.workers.iter().filter(|w| w.kind == "review").count(), 1);
    }


    // ---- characterization tests (coverage audit)

    #[tokio::test]
    async fn characterizes_session_env_is_the_shared_mcp_env_contract() {
        let r = setup("Build", |c: &Ctx| c.answer("x"));
        r.run().await;
        let opened = r.rt.opened.lock().unwrap().clone();
        let req = &opened[0];
        let channel = ChannelId::parse(&req.mcp_env.iter().find(|(k, _)| k == cortex_tools::ENV_CHANNEL_ID).unwrap().1).unwrap();
        let secret = &req.mcp_env.iter().find(|(k, _)| k == cortex_tools::ENV_CHANNEL_SECRET).unwrap().1;
        assert_eq!(req.mcp_env, cortex_tools::mcp_env(std::path::Path::new("/tmp/cortex-test-home"), &r.at, &channel, secret));
        assert_eq!(req.session_id, format!("{}-coordinator", r.at.task));
    }

    #[tokio::test]
    async fn characterizes_a_failed_coordinator_turn_discards_the_session_and_the_next_turn_opens_a_new_one() {
        // the first turn ends in an engine error; the nudge turn must run in a fresh session that can finish the task
        struct Flaky(Arc<ScriptedRuntime>, AtomicUsize);
        struct FlakySession(Box<dyn AgentSession>, bool);
        impl AgentRuntime for Flaky {
            fn open_session(&self, req: SessionRequest) -> BoxFuture<'_, Result<Box<dyn AgentSession>, RuntimeError>> {
                Box::pin(async move {
                    let inner = self.0.open_session(req).await?;
                    let first = self.1.fetch_add(1, Ordering::SeqCst) == 0;
                    Ok(Box::new(FlakySession(inner, first)) as Box<dyn AgentSession>)
                })
            }
        }
        impl AgentSession for FlakySession {
            fn prompt<'a>(&'a self, text: &'a str, on_event: OnEvent<'a>) -> BoxFuture<'a, Result<StopReason, RuntimeError>> {
                Box::pin(async move {
                    if self.1 {
                        return Err(RuntimeError::failed("engine crashed"));
                    }
                    self.0.prompt(text, on_event).await
                })
            }
            fn cancel(&self) -> BoxFuture<'_, ()> {
                self.0.cancel()
            }
            fn close(&self) -> BoxFuture<'_, ()> {
                self.0.close()
            }
        }
        let fx = Fixture::new();
        let scripted = ScriptedRuntime::new(fx.store.clone(), |c: &Ctx| c.answer("recovered"));
        let rt = Arc::new(Flaky(scripted.clone(), AtomicUsize::new(0)));
        let at = TaskService::new(fx.store.clone()).create_and_start(fx.project.id(), "g").unwrap();
        let mut cfg = OrchestratorConfig::new("/tmp/cortex-test-home");
        cfg.poll = Duration::from_millis(10);
        let orch = Orchestrator::new(fx.store.clone(), rt, resources(), Arc::new(Notifier::new()), cfg, at.clone(), CancelToken::new());
        tokio::time::timeout(Duration::from_secs(10), orch.run()).await.unwrap();
        let t = TaskRepo::get(&*fx.store, &at).unwrap().unwrap();
        assert_eq!((t.state(), t.answer()), (TaskState::Completed, Some("recovered")));
        assert_eq!(scripted.opened.lock().unwrap().len(), 2, "a broken session is not reused");
        let tr = TranscriptLog::read(&*fx.store, &at, "coordinator").unwrap();
        assert!(tr.iter().any(|e| e["kind"] == "turn_end" && e["error"] == "engine crashed"));
    }
}

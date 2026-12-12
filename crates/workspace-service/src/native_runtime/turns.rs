//! Engine turn delivery, retry, and outcome evidence.
use super::*;
use crate::native_owner_controls::TurnInput;
use crate::native_route_hold::{Attempt as RouteAttempt, RouteKey, LIMITED};
use crate::native_sessions::{LaunchInterrupts, SteeringPrompt};
use cortex_core::error::PromptFailure;

/// Runtime follow-up prompts (no result yet, a pending command reply, a refused
/// result) one worker turn receives; after them the turn ends without a result.
const COMMAND_CONTINUATIONS: usize = 2;
/// The hard deadline for a coordinator or handoff session to start (engine admission
/// and handshake). A start that misses it is retried once on the same route.
pub(super) const TURN_START_DEADLINE: Duration = Duration::from_secs(10 * 60);

/// The role name a start retry records.
fn role_name(role: &SessionRole) -> &'static str {
    match role {
        SessionRole::Coordinator => "coordinator",
        SessionRole::ActiveSteering => "active_steering",
        SessionRole::PeerCoordination { .. } => "peer_coordination",
        SessionRole::OwnerDecision { .. } => "owner_decision",
        SessionRole::Handoff { .. } => "handoff",
        SessionRole::DependencyHandoff { .. } => "dependency_handoff",
        SessionRole::SharedConflict { .. } => "shared_conflict",
        SessionRole::TechnicalRecovery { .. } => "technical_recovery",
        SessionRole::Worker { .. } => "worker",
    }
}

/// The origin recorded with an interrupted worker attempt's end (`ATTEMPT_ENDED`),
/// from its cause and failure class; `None` for an end the model or engine made.
pub(super) fn interruption_origin(cause: &str, class: &str) -> Option<&'static str> {
    match (cause, class) {
        (_, "owner_paused") => Some("owner"),
        ("native_service_stopped", _) => Some("service_stop"),
        ("native_task_interrupted", _) => Some("runtime"),
        _ => None,
    }
}

struct TurnMarker {
    state_and_revision: (String, i64),
    has_synthesis: bool,
}

impl Runtime {
    /// One runtime turn with the degenerate-turn watchdog (see
    /// `native_sessions::degenerate`). A coordinator turn that degenerated without
    /// changing the task's state or plan revision runs once more, with the same
    /// prompt, in a fresh engine session; when that degenerates too, the coordinator
    /// moves to another qualified model (`NATIVE_COORDINATOR_ESCALATED`, preferably
    /// the other engine) and runs the turn there. Only when no other model exists, or
    /// it degenerates as well, does the turn end with `native_turn_degenerate`, which
    /// the no-stop policy turns into a continuation on an escalated rung, never an
    /// owner hold. A worker's degenerate turn ends with its node still open and its
    /// session terminated, so the lost-worker path replaces it in a fresh session on
    /// an escalated route (another model or engine) at the next step, every time.
    pub(super) async fn turn(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        role: SessionRole,
        route: SessionRoute,
        prompt: &str,
        cancelled: watch::Receiver<bool>,
    ) -> CoreResult<()> {
        const DEGENERATE: &str = "native_turn_degenerate";
        let assignment = match &role {
            SessionRole::Worker { assignment } => Some(assignment.clone()),
            SessionRole::Coordinator
            | SessionRole::ActiveSteering
            | SessionRole::PeerCoordination { .. }
            | SessionRole::OwnerDecision { .. }
            | SessionRole::Handoff { .. }
            | SessionRole::DependencyHandoff { .. }
            | SessionRole::SharedConflict { .. }
            | SessionRole::TechnicalRecovery { .. } => None,
        };
        let retry = route.clone();
        let before = self.turn_marker(task).await?;
        match self
            .turn_once(task, owner, role, route, prompt, cancelled.clone(), None)
            .await
        {
            Err(error) if error.code() == DEGENERATE => {}
            other => return self.keep_committed_turn(task, &before, other).await,
        }
        if assignment.is_some() {
            // The replacement routes as an escalated redispatch of the same node.
            return Ok(());
        }
        // A degenerate turn that still changed the task (a plan, a question) stands;
        // the driver continues from that state as after any other turn.
        if self.turn_marker(task).await?.state_and_revision != before.state_and_revision {
            return Ok(());
        }
        match self
            .turn_once(
                task,
                owner,
                SessionRole::Coordinator,
                retry.clone(),
                prompt,
                cancelled.clone(),
                None,
            )
            .await
        {
            Err(error) if error.code() == DEGENERATE => {}
            other => return self.keep_committed_turn(task, &before, other).await,
        }
        if self.turn_marker(task).await?.state_and_revision != before.state_and_revision {
            return Ok(());
        }
        // Never the same model a third time: move the coordinator to another one.
        let current = self.coordinator_route(task, Some(retry)).await?;
        let Some(alternate) = self
            .escalate_coordinator(task, &current, DEGENERATE)
            .await?
        else {
            return Err(CoreError::Refused(DEGENERATE));
        };
        match self
            .turn_once(
                task,
                owner,
                SessionRole::Coordinator,
                alternate,
                prompt,
                cancelled,
                None,
            )
            .await
        {
            Err(error) if error.code() == DEGENERATE => Err(CoreError::Refused(DEGENERATE)),
            other => self.keep_committed_turn(task, &before, other).await,
        }
    }

    /// A tool can commit a plan, result or question before the prompt reply is
    /// lost. Keep that checkpoint rather than stopping or replaying the turn.
    async fn keep_committed_turn(
        &self,
        task: &str,
        before: &TurnMarker,
        result: CoreResult<()>,
    ) -> CoreResult<()> {
        if matches!(&result, Err(error) if error.code() == "native_turn_outcome_unknown") {
            let after = self.turn_marker(task).await?;
            // Submitting the final synthesis can commit without changing state or revision.
            if after.state_and_revision != before.state_and_revision
                || (!before.has_synthesis && after.has_synthesis)
            {
                return Ok(());
            }
        }
        result
    }

    /// Move the task's coordinator to another qualified model than `current`
    /// (preferably another engine or account), recorded as
    /// `NATIVE_COORDINATOR_ESCALATED`. Later coordinator turns of the task use it
    /// until the owner chooses a model again. `None` when no other model qualifies.
    ///
    /// An Auto task never takes the manual alternate below: the route that just
    /// failed (`current`) is ruled out and the shared availability decision picks
    /// the cheapest route that keeps the task's requirement among the allowed
    /// routes no retained hold applies to (`recover_auto_route`). When none does,
    /// the answer is `None` and the caller stops with its own explicit reason.
    pub(crate) async fn escalate_coordinator(
        &self,
        task: &str,
        current: &SessionRoute,
        reason: &str,
    ) -> CoreResult<Option<SessionRoute>> {
        match self
            .recover_auto_route(task, Some((current, reason)))
            .await?
        {
            escalation::Recovery::Moved(route) => return Ok(Some(route)),
            escalation::Recovery::Stopped => return Ok(None),
            escalation::Recovery::NotAuto => {}
        }
        // Even a manual task's alternate never lands on a route a retained hold applies to.
        let (holds, _) = self.read_holds().await?;
        let profile = self.task_profile(task).await.unwrap_or(Value::Null);
        let Some(pin) = crate::native_routes::profile_scope::scoped(&profile, || {
            self.routes
                .alternate_coordinator_pin_held(&self.host.root, current, &holds)
        })?
        else {
            return Ok(None);
        };
        let route = match crate::native_routes::profile_scope::scoped(&profile, || {
            self.routes.pinned_route(&self.host.root, &pin, None)
        }) {
            Ok(route) => route,
            Err(_) => return Ok(None),
        };
        if reason == "authentication" && route.connection == current.connection {
            return Ok(None);
        }
        let t = task.to_owned();
        let record = json!({"pin":pin,"reason":reason,"from":{"connection":current.connection,"model":current.model},
            "to":{"connection":route.connection,"model":route.model}});
        self.host
            .executor
            .write(move |db| {
                cortex_core::lifecycle::event_tx(db, &t, "NATIVE_COORDINATOR_ESCALATED", record)?;
                Ok(())
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        Ok(Some(route))
    }
    /// Read the durable checkpoint indicators together, without loading synthesis text.
    async fn turn_marker(&self, task: &str) -> CoreResult<TurnMarker> {
        let t = task.to_owned();
        self.host
            .executor
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT state,revision,synthesis IS NOT NULL FROM runtime_tasks WHERE task_id=?",
                    [&t],
                    |r| {
                        Ok(TurnMarker {
                            state_and_revision: (r.get(0)?, r.get(1)?),
                            has_synthesis: r.get(2)?,
                        })
                    },
                )?)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }
    pub(super) async fn turn_once(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        role: SessionRole,
        route: SessionRoute,
        prompt: &str,
        cancelled: watch::Receiver<bool>,
        launch: Option<LaunchTicket>,
    ) -> CoreResult<()> {
        self.turn_once_scoped(
            task, owner, role, route, prompt, cancelled, launch, None, None,
        )
        .await
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn turn_once_scoped(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        mut role: SessionRole,
        mut route: SessionRoute,
        prompt: &str,
        cancelled: watch::Receiver<bool>,
        mut launch: Option<LaunchTicket>,
        merge_handoff: Option<&str>,
        steering: Option<SteeringSnapshot>,
    ) -> CoreResult<TurnOutcome> {
        // A Pull resolver can use normal runtime turns only under its one
        // live, bound driver. A restart cannot replay this Git authorization.
        if self.host.workspace_state.is_some() && !self.pull_drivers.lock().await.contains(task) {
            let task = task.to_owned();
            let resolver = self
                .host
                .executor
                .read(move |db| crate::native_controls::pull_resolver(db, &task))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if resolver {
                return Err(CoreError::Refused("pull_resolution_not_active"));
            }
        }
        // The task's settings must still be readable before any turn starts.
        self.task_settings(task).await?;
        let active_steering = matches!(role, SessionRole::ActiveSteering);
        let owner_decision = matches!(role, SessionRole::OwnerDecision { .. });
        let scoped_coordination = matches!(
            role,
            SessionRole::PeerCoordination { .. }
                | SessionRole::DependencyHandoff { .. }
                | SessionRole::SharedConflict { .. }
                | SessionRole::TechnicalRecovery { .. }
        );
        let coordinator =
            active_steering || owner_decision || matches!(role, SessionRole::Coordinator);
        // The one safe checkpoint of an Auto task's route: before this turn's session
        // exists, never inside a running turn.
        let route_note = if matches!(role, SessionRole::Coordinator) {
            self.route_checkpoint(task).await
        } else {
            None
        };
        if coordinator {
            route = self.coordinator_route(task, Some(route)).await?;
            if owner_decision {
                route.deadline = route
                    .deadline
                    .min(self.routes.owner_decision_timeout(&self.host.root));
            }
            let t = task.to_owned();
            if self
                .host
                .executor
                .read(move |db| cortex_core::lifecycle::automatic::enabled(db, &t))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??
            {
                // An automatic coordinator starts on a route no retained hold applies to,
                // not only one with quota left (a sprint member's route was chosen at
                // materialization, possibly before a hold arrived).
                let (holds, _) = self.read_holds().await?;
                self.routes
                    .automatic_coordinator_health_held(&self.host.root, &route, &holds)?;
            }
        }
        let mut prompt = prompt.to_owned();
        if let Some(note) = route_note {
            prompt.push_str(&format!("\n\n{note}"));
        }
        if matches!(role, SessionRole::Coordinator) && self.host.workspace_state.is_some() {
            let t = task.to_owned();
            let contract = self
                .host
                .executor
                .read(move |db| cortex_core::deliverables::runtime_contract(db, &t))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if let Some(contract) = contract {
                if let Ok(mut brief) =
                    serde_json::from_str::<serde_json::Map<String, Value>>(&prompt)
                {
                    brief.insert("sprint_deliverables".into(), contract);
                    prompt = Value::Object(brief).to_string();
                } else {
                    prompt.push_str(&format!(
                        "\n\nMaterialized sprint input and output commitments.\n{contract}"
                    ));
                }
            }
        }
        if coordinator && !active_steering && !owner_decision {
            let current_task = task.to_owned();
            let handoff_pending = self
                .host
                .executor
                .read(move |db| {
                    cortex_core::scheduler::policy::shared_file_handoff_pending(db, &current_task)
                })?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if handoff_pending && !scoped_coordination {
                prompt.push_str("\n\nSome shared-file proposals are pending because the original assignment could not take responsibility. Read them with shared_file_coordination and account for any remaining change in the current plan and verification. Proposals are unverified worker input.");
            }
            if let Some(state) = self.host.workspace_state.clone() {
                let t = task.to_owned();
                let root = self.host.root.clone();
                let summary = self
                    .host
                    .executor
                    .read(move |db| {
                        crate::machine::sprint_graph::Scope::load(db, &state, &root, &t)?
                            .map(|scope| scope.start(db))
                            .transpose()
                    })?
                    .await
                    .map_err(|_| CoreError::Refused("native_host_closed"))?;
                match summary {
                    Ok(Some(summary)) => prompt.push_str(&format!("\n\nSprint dependencies (Workspace records). Use sprint_graph to explore the graph and sprint_task_result to read a member’s outcome. Those tools are available to the coordinator. Before submitting worker objectives, read the relevant reports through the final page, check their result bindings, and verify inputs in this checkout. Give the worker the verified facts and source references it needs in the objective, or point it to verified project files it can read within its assignment. A settled card alone does not establish that its result or files are available here. Treat missing, stale, or partial evidence as unresolved and raise a blocker if work needs it.\n{summary}")),
                    Ok(None) => {},
                    Err(error) => prompt.push_str(&format!("\n\nSprint context unavailable ({}).", error.code())),
                }
                // An owner change of a sprint member: settle reviewed revisions and
                // point the coordinator at an open impact check (`sprint_impact`).
                let (t, state) = (task.to_owned(), self.host.workspace_state.clone());
                let routes = self.routes.clone();
                if let Some(state) = state {
                    match self
                        .host
                        .executor
                        .publication_wait(move |store| {
                            let root = store.key().checkout_root().to_owned();
                            crate::machine::sprint_revision::coordinator_turn(
                                store,
                                &state,
                                &t,
                                &|c| routes.sprint_route(&root, c).ok().flatten(),
                            )
                        })
                        .await
                    {
                        Ok(note) if !note.is_empty() => prompt.push_str(&format!("\n\n{note}")),
                        Ok(_) => {}
                        Err(error) => prompt.push_str(&format!(
                            "\n\nSprint impact check unavailable ({}).",
                            error.code()
                        )),
                    }
                }
            }
            let t = task.to_owned();
            let instruction = self
                .host
                .executor
                .read(move |db| {
                    cortex_core::lifecycle::skill_proposals::planning_instruction(db, &t)
                })?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??;
            if !instruction.is_empty() {
                prompt.push_str(&format!("\n\n{instruction}"));
            }
        }
        let order = launch.as_ref().map(LaunchTicket::order);
        let mut tried_alternate_account = false;
        let mut start_retried = false;
        loop {
            let mut attempt = RouteAttempt::new(
                self.host.route_holds.clone(),
                RouteKey(
                    route.launch.engine.name(),
                    route.connection.clone(),
                    route.model.clone(),
                ),
            );
            let result = self
                .turn_once_attempt(
                    task,
                    owner,
                    role.clone(),
                    route.clone(),
                    &prompt,
                    cancelled.clone(),
                    launch.take(),
                    &mut attempt,
                    merge_handoff,
                    steering,
                )
                .await;
            if !start_retried
                && !*self.stop.borrow()
                && !*cancelled.borrow()
                && matches!(&result, Err(error) if error.code() == crate::native_sessions::TURN_START_TIMEOUT)
            {
                // One automatic retry of a session that never started, on the same route.
                start_retried = true;
                let (t, r) = (task.to_owned(), role_name(&role));
                if let Ok(reply) = self.host.executor.write(move |db| {
                    cortex_core::lifecycle::event_tx(
                        db,
                        &t,
                        "NATIVE_TURN_START_RETRIED",
                        json!({"reason":crate::native_sessions::TURN_START_TIMEOUT,"role":r,
                            "deadline_seconds":TURN_START_DEADLINE.as_secs()}),
                    )?;
                    Ok(())
                }) {
                    let _ = reply.await;
                }
                eprintln!(
                    "workspace-service: a {} session did not start within {} s; retrying once on the same route",
                    role_name(&role),
                    TURN_START_DEADLINE.as_secs()
                );
                continue;
            }
            if scoped_coordination {
                return result;
            }
            if coordinator
                && matches!(&result, Err(e) if matches!(e.code(),
                "engine_authentication_required" | "engine_authentication_required_before_work"))
            {
                let t = task.to_owned();
                let incident =
                    json!({"connection":route.connection,"engine":route.launch.engine.name()});
                self.host
                    .executor
                    .write(move |db| {
                        cortex_core::lifecycle::event_tx(
                            db,
                            &t,
                            "NATIVE_AUTOMATIC_AUTH_BLOCKED",
                            incident,
                        )?;
                        Ok(())
                    })?
                    .await
                    .map_err(|_| CoreError::Refused("native_host_closed"))??;
                if matches!(role, SessionRole::Coordinator)
                    && merge_handoff.is_none()
                    && !tried_alternate_account
                    && !*self.stop.borrow()
                    && !*cancelled.borrow()
                    && matches!(&result, Err(e) if e.code() == "engine_authentication_required_before_work")
                {
                    if let Some(alternate) = self
                        .escalate_coordinator(task, &route, "authentication")
                        .await?
                    {
                        route = alternate;
                        tried_alternate_account = true;
                        continue;
                    }
                }
                return Err(CoreError::Refused("engine_authentication_required"));
            }
            if active_steering
                || owner_decision
                || merge_handoff.is_some()
                || !matches!(&result, Err(error) if error.code() == LIMITED)
            {
                return result;
            }
            if *self.stop.borrow() || *cancelled.borrow() {
                return Ok(TurnOutcome::Ordinary);
            }
            let channel = attempt
                .refused_channel
                .take()
                .expect("confirmed provider refusal");
            if let SessionRole::Worker { assignment } = &mut role {
                let t = task.to_owned();
                let o = owner.clone();
                let old = assignment.clone();
                let result = self
                    .host
                    .executor
                    .write(move |db| {
                        cortex_core::scheduler::replace_provider_refused_claim_tx(
                            db, &t, &o, &old, &channel,
                        )
                    })?
                    .await
                    .map_err(|_| CoreError::Refused("native_host_closed"))?;
                match result {
                    Ok(new) => {
                        if let Ok(mut brief) = serde_json::from_str::<Value>(&prompt) {
                            if brief.is_object() && brief["assignment_ref"] == json!(*assignment) {
                                brief["assignment_ref"] = json!(new);
                                prompt = brief.to_string();
                            }
                        }
                        if let Ok(mut brief) = serde_json::from_str::<Value>(&prompt) {
                            if brief["assignment_ref"].as_str() == Some(assignment.as_str()) {
                                brief["assignment_ref"] = json!(new);
                                prompt = brief.to_string();
                            }
                        }
                        *assignment = new;
                        let order = order.clone().unwrap_or_default();
                        launch = Some(
                            order.push(assignment.clone(), self.host.capacity_changed.clone()),
                        );
                    }
                    // A durable pause, replan, or result wins over a retry.
                    Err(error) if error.code() == "native_provider_retry_claim_changed" => {
                        return Ok(TurnOutcome::Ordinary)
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    async fn worker_fact_memory(
        &self,
        task: &str,
        assignment: &str,
        checkout: &std::path::Path,
    ) -> Option<Value> {
        use cortex_core::strategy::memory;
        let (task, assignment, checkout) =
            (task.to_owned(), assignment.to_owned(), checkout.to_owned());
        self.host
            .executor
            .read(move |db| {
                let scope: String = db.query_row(
                    "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                    (&task, &assignment),
                    |r| r.get(0),
                )?;
                let scope = cortex_core::scheduler::policy::effective_scope_tx(
                    db,
                    &task,
                    Some(&assignment),
                    &scope,
                )?;
                memory::select(
                    db,
                    &task,
                    &scope,
                    crate::native_project::scope_covers,
                    |path| crate::native_project::memory_sha256(&checkout, path),
                    memory::BRIEF_BYTES,
                )
            })
            .ok()?
            .await
            .ok()?
            .ok()
            .flatten()
    }

    async fn turn_once_attempt(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        role: SessionRole,
        route: SessionRoute,
        prompt: &str,
        mut cancelled: watch::Receiver<bool>,
        launch: Option<LaunchTicket>,
        attempt: &mut RouteAttempt,
        merge_handoff: Option<&str>,
        steering: Option<SteeringSnapshot>,
    ) -> CoreResult<TurnOutcome> {
        if self.archive_fenced(task, true).await? {
            return Err(CoreError::Refused("task_archived"));
        }
        // From here until the turn ends the scheduling watchdog sees a live turn,
        // including the engine-start and command-admission waits inside it.
        let _live = self.live_turn(task);
        let assignment = match &role {
            SessionRole::Worker { assignment } => Some(assignment.clone()),
            _ => None,
        };
        let is_worker = assignment.is_some();
        // Only the engine start of a technical-recovery turn is bounded by the
        // route's protocol deadline; its reply has its own budget after delivery.
        let technical_start = matches!(role, SessionRole::TechnicalRecovery { .. })
            .then(|| tokio::time::Instant::now() + route.deadline);
        // A coordinator or handoff session that never starts (engine admission and
        // handshake) ends at a hard deadline instead of holding its driver for hours;
        // `turn_once_scoped` retries it once on the same route.
        let (start_budget, start_timeout) = if technical_start.is_none() && !is_worker {
            (
                Some(TURN_START_DEADLINE),
                crate::native_sessions::TURN_START_TIMEOUT,
            )
        } else {
            (None, "technical_recovery_start_timeout")
        };
        // Each scoped turn's whole-turn budget runs from prompt delivery, never from
        // launch: the route deadline bounds one protocol request, and a launch-slot
        // wait or a cold engine start is not the model's time.
        let budget = turn_limits::whole_turn_budget(&*self.routes, &self.host.root, &role);
        let peer_turn = matches!(
            role,
            SessionRole::DependencyHandoff { .. }
                | SessionRole::PeerCoordination { .. }
                | SessionRole::SharedConflict { .. }
        );
        let decision = match &role {
            SessionRole::OwnerDecision { obstacle } => Some(obstacle.clone()),
            _ => None,
        };
        let last_decision_turn =
            matches!(role, SessionRole::DependencyHandoff { repair: true, .. });
        // The limits the model is shown, from the runtime's own records.
        let mut limits = {
            let (t, a) = (task.to_owned(), assignment.clone());
            self.host
                .executor
                .read(move |db| turn_limits::recorded(db, &t, a.as_deref()))?
                .await
                .map_err(|_| CoreError::Refused("native_host_closed"))??
        };
        limits.budget = budget;
        limits.last_decision_turn = last_decision_turn;
        limits.tool_calls = Some(if is_worker {
            crate::native_turn_guard::WORKER_CALL_CEILING
        } else {
            crate::native_turn_guard::COORDINATOR_CALL_CEILING
        });
        let active_steering = matches!(role, SessionRole::ActiveSteering);
        // Register owner guidance/stop before dispatch: dispatch already reports the
        // worker ready, and a message sent at that moment must reach it.
        let (sender, mut guidance) = tokio::sync::mpsc::channel(8);
        let (worker_stop, mut worker_cancelled) = watch::channel(false);
        let (worker_done, worker_finished) = watch::channel(false);
        if let Some(a) = &assignment {
            self.guidance.lock().await.insert(a.clone(), sender);
            self.host
                .worker_stops
                .lock()
                .await
                .insert(a.clone(), (worker_stop, worker_finished));
        }
        let mut stop = self.stop.subscribe();
        let launch = launch.map(|ticket| {
            WorkerLaunch::new(
                ticket,
                stop.clone(),
                cancelled.clone(),
                worker_cancelled.clone(),
            )
        });
        let driver = match self
            .host
            .dispatch_managed(
                task.into(),
                owner.clone(),
                role,
                route,
                launch,
                Some((
                    attempt,
                    LaunchInterrupts {
                        service: stop.clone(),
                        batch: cancelled.clone(),
                        worker: worker_cancelled.clone(),
                        technical_start,
                        start_budget,
                        start_timeout,
                    },
                )),
            )
            .await
        {
            Ok(driver) => driver,
            Err(error) => {
                if let Some(a) = &assignment {
                    self.guidance.lock().await.remove(a);
                    self.host.worker_stops.lock().await.remove(a);
                    // A start the service stop cut short is the runtime's restart: the
                    // next service retries the node on the same route.
                    if error.code() == "native_service_stopped" || *stop.borrow() {
                        if let Err(recorded) = self.record_start_stopped(task, a).await {
                            eprintln!(
                                "workspace-service: a worker start ended by the service stop was not recorded ({})",
                                recorded.code()
                            );
                        }
                    }
                }
                match error.code() {
                    // No launch to settle. The batch reconciles the current task state.
                    "native_task_interrupted" => {
                        return Ok(if active_steering {
                            TurnOutcome::SteeringUnconfirmed
                        } else {
                            TurnOutcome::Ordinary
                        })
                    }
                    "engine_authentication_required_before_work" if !is_worker => {
                        return Err(error)
                    }
                    // A worker start failure that ended only its own attempt: the
                    // lost-worker path retries or reroutes this node while the batch's
                    // other workers and their commands keep running.
                    "native_worker_stopped_before_launch"
                    | "engine_authentication_required_before_work"
                    | crate::native_sessions::WORKER_START_FAILED => {
                        worker_done.send_replace(true);
                        return Ok(TurnOutcome::Ordinary);
                    }
                    _ => return Err(error),
                }
            }
        };
        driver.treat_refusal_as_degenerate();
        limits.context = driver.observed_context();
        // Workers carry `limits` inside their execution brief, composed below.
        let scoped_prompt = turn_limits::attach(prompt, &limits);
        // Cheap early checks of what this worker changes; dropped when the turn ends.
        let _early = match &assignment {
            Some(a) => {
                let sender = self.guidance.lock().await.get(a).cloned();
                self.host.start_early_checks(task, owner, a, sender).await
            }
            None => None,
        };
        if let Some(snapshot) = steering {
            // Admission and session configuration can wait for the machine's
            // shared launch slot. The reply budget starts at prompt delivery.
            let input = SteeringPrompt {
                after: snapshot.after,
                through: snapshot.through,
                deadline: tokio::time::Instant::now()
                    + self.routes.active_steering_timeout(&self.host.root),
            };
            let confirmed = if *stop.borrow_and_update() || *cancelled.borrow() {
                Ok(false)
            } else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => Ok(false),
                    _ = cancelled.changed() => Ok(false),
                    _ = tokio::time::sleep_until(input.deadline) => driver.expire_steering().await,
                    reply = driver.prompt_active_steering(&scoped_prompt, input) => reply.map(|reply| reply.steering_confirmed),
                }
            };
            // Neither the prompt deadline nor a worker ending can drop the owned
            // shutdown. It observes process exit or records an ambiguous settlement.
            let settled = driver.shutdown_managed(None).await;
            if matches!(confirmed, Ok(true)) {
                attempt.succeeded();
            }
            settled?;
            return confirmed.map(|confirmed| {
                if confirmed {
                    TurnOutcome::SteeringConfirmed
                } else {
                    TurnOutcome::SteeringUnconfirmed
                }
            });
        }
        if let Some(obstacle) = decision {
            let reply_budget =
                budget.unwrap_or_else(|| self.routes.owner_decision_timeout(&self.host.root));
            let admission_deadline = tokio::time::Instant::now() + reply_budget;
            let result = if *stop.borrow_and_update() || *cancelled.borrow() {
                Err(CoreError::Refused("native_task_interrupted"))
            } else {
                let turn = async {
                    if !obstacle.starts_with("wqc_") {
                        return tokio::time::timeout_at(admission_deadline, driver.prompt(&scoped_prompt))
                            .await
                            .map_err(|_| CoreError::Refused("owner_decision_turn_timeout"))?
                            .map(|_| ());
                    }
                    let (delivered, delivery_seen) = tokio::sync::oneshot::channel();
                    let prompt = driver.prompt_owner_decision(&scoped_prompt, delivered);
                    tokio::pin!(prompt);
                    let sent = tokio::select! {
                        biased;
                        sent = delivery_seen => match sent {
                            Ok(sent) if sent < admission_deadline => sent,
                            Ok(_) => return Err(CoreError::Refused("owner_decision_turn_timeout")),
                            Err(_) => return prompt.await.map(|_| ()),
                        },
                        _ = tokio::time::sleep_until(admission_deadline) => return Err(CoreError::Refused("owner_decision_turn_timeout")),
                        result = &mut prompt => return result.map(|_| ()),
                    };
                    let (task, proposal, channel) =
                        (task.to_owned(), obstacle.clone(), driver.channel_id().to_owned());
                    self.host.executor.write(move |db| {
                        cortex_core::lifecycle::waits::question_consultation::record_dispatch(
                            db, &task, &proposal, &channel,
                        )
                    })?
                    .await
                    .map_err(|_| CoreError::Refused("native_host_closed"))??;
                    let reply_budget = reply_budget.min(crate::native_sessions::worker_question::CONSULTATION_DEADLINE);
                    tokio::time::timeout_at(sent + reply_budget, prompt)
                        .await
                        .map_err(|_| CoreError::Refused("owner_decision_turn_timeout"))?
                        .map(|_| ())
                };
                tokio::select! {
                    biased;
                    _ = stop.changed() => Err(CoreError::Refused("native_service_stopped")),
                    _ = cancelled.changed() => Err(CoreError::Refused("native_task_interrupted")),
                    result = turn => result,
                }
            };
            // Fence a late tool call in the writer transaction before awaiting
            // process settlement. A decision already committed wins this race.
            let fallback = if !*stop.borrow() && !*cancelled.borrow() {
                let reason = match &result {
                    Ok(()) => "no_decision",
                    Err(error) if error.code() == "owner_decision_turn_timeout" => "timeout",
                    Err(_) => "turn_failed",
                };
                self.fallback_owner_decision(task, owner, &obstacle, reason)
                    .await
            } else {
                Ok(false)
            };
            if result.is_ok() {
                attempt.succeeded();
            }
            driver.shutdown_managed(None).await?;
            fallback?;
            return Ok(TurnOutcome::Ordinary);
        }
        if let Some(deadline) = technical_start {
            let reply_budget =
                budget.unwrap_or_else(|| self.routes.technical_recovery_timeout(&self.host.root));
            let result = if *stop.borrow_and_update() || *cancelled.borrow() {
                Err(CoreError::Refused("native_task_interrupted"))
            } else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => Err(CoreError::Refused("native_service_stopped")),
                    _ = cancelled.changed() => Err(CoreError::Refused("native_task_interrupted")),
                    result = driver.prompt_technical(&scoped_prompt, deadline, reply_budget) => result.map(|_| ()),
                }
            };
            driver.shutdown_managed(None).await?;
            if result.is_ok() {
                attempt.succeeded();
            }
            return result.map(|_| TurnOutcome::Ordinary);
        }
        if let Some(deadline) = budget
            .filter(|_| peer_turn)
            .map(|budget| tokio::time::Instant::now() + budget)
        {
            let result = if *stop.borrow_and_update() || *cancelled.borrow() {
                Err(CoreError::Refused("native_task_interrupted"))
            } else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => Err(CoreError::Refused("native_service_stopped")),
                    _ = cancelled.changed() => Err(CoreError::Refused("native_task_interrupted")),
                    _ = tokio::time::sleep_until(deadline) => Err(CoreError::Refused("peer_coordination_turn_timeout")),
                    result = driver.prompt(&scoped_prompt) => result.map(|_| ()),
                }
            };
            driver.shutdown_managed(None).await?;
            if result.is_ok() {
                attempt.succeeded();
            }
            return result.map(|_| TurnOutcome::Ordinary);
        }
        // How the turn ended, as the runtime observed it; recorded for a worker below.
        let shutdown = self.stop.subscribe();
        let turn: CoreResult<&'static str> = if *stop.borrow_and_update() || *cancelled.borrow() {
            Err(CoreError::Refused("native_service_stopped"))
        } else if *worker_cancelled.borrow() {
            Ok("owner_stopped")
        } else {
            tokio::select! {
                result = async {
                    let mut handled_refusal = if is_worker { driver.event_cursor().await? } else { 0 };
                    let mut continuations = 0;
                    let mut worker_prompt = None;
                    if let (Some(assignment), Ok(mut brief)) = (&assignment, serde_json::from_str::<Value>(prompt)) {
                        if brief["stage"] == "execution" {
                            if brief["assignment_ref"] != *assignment {
                                return Err(CoreError::Refused("native_worker_brief_assignment_mismatch"));
                            }
                            if let Some(fields) = brief.as_object_mut() {
                                fields.remove("fact_memory");
                                fields.remove("required_reports_delivered");
                            }
                            if let Some(memory) = self.worker_fact_memory(task, assignment, driver.memory_checkout()).await {
                                brief["fact_memory"] = memory;
                            }
                            if let Some(note) = driver.continuation_note() {
                                brief["session_continuation"] = note;
                            }
                            brief["limits"] = limits.render();
                            // Required reports are read for the worker at dispatch, so the
                            // first submission needs no unread-report refusal round.
                            if let Some(delivered) = driver.deliver_required_reports().await? {
                                brief["required_reports_delivered"] = delivered;
                            }
                            worker_prompt = Some(driver.prepare_assignment_brief(owner, brief).await?);
                        }
                    }
                    let delivered_at = tokio::time::Instant::now();
                    self.guided_prompt(
                        &driver, TurnInput::Prompt(worker_prompt.as_deref().unwrap_or(&scoped_prompt).into()),
                        &mut guidance, is_worker,
                    ).await?;
                    if let Some(request) = merge_handoff {
                        let (t, request, channel) = (
                            task.to_owned(), request.to_owned(), driver.channel_id().to_owned(),
                        );
                        self.host.executor.write(move |db| {
                            cortex_core::lifecycle::event_tx(db, &t, "WORKSPACE_MERGE_HANDOFF_DELIVERED",
                                json!({"request":request,"channel_id":channel})).map(|_| ())
                        })?.await.map_err(|_| CoreError::Refused("native_host_closed"))??;
                    }
                    attempt.succeeded();
                    let mut dependency_advice = None;
                    loop {
                        if *shutdown.borrow() {
                            return Err(CoreError::Refused("native_service_stopped"));
                        }
                        let wake = self.wake.notified();
                        let dependency_changed = self.host.dependency_changed.notified();
                        tokio::pin!(wake, dependency_changed);
                        wake.as_mut().enable();
                        dependency_changed.as_mut().enable();
                        use crate::native_sessions::SessionWait;
                        match driver.wait_state().await? {
                            // A running command keeps its original supervision and
                            // receipt. Do not start a new prompt to deliver it.
                            SessionWait::Command(mut done) if driver.worker_refused() => {
                                let _ = done.wait_for(|settled| *settled).await;
                                return Ok("worker_refusal");
                            }
                            _ if driver.worker_refused() => return Ok("worker_refusal"),
                            SessionWait::DependencyCheckpoint => return Ok("dependency_checkpoint"),
                            // The worker has asked the runtime to watch the job: end the
                            // engine session; the node parks with no live session.
                            SessionWait::ExternalJobWatch => return Ok("external_job_watch"),
                            SessionWait::DependencyPending(wait) => {
                                let producer = wait["producer"].as_str();
                                let unresolved = wait["unresolved_plan"].as_str();
                                let producer_unavailable = wait["producer_unavailable"] == true;
                                let marker = (wait["wait_id"].clone(), wait["producer"].clone(),
                                    wait["unresolved_plan"].clone(), producer_unavailable);
                                if (producer.is_some() || unresolved.is_some()) && dependency_advice.as_ref() != Some(&marker) {
                                    dependency_advice = Some(marker);
                                    let status = if producer_unavailable {
                                        "The linked producer ended without an accepted result. Preserve your completed work and report what still requires that producer.".to_owned()
                                    } else if let Some(producer) = producer {
                                        format!("Cortex linked your reported dependency to producer {producer}. Its result is still pending.")
                                    } else {
                                        "The coordinator turn returned without a confirmed dependency decision.".to_owned()
                                    };
                                    let next = if producer_unavailable {
                                        "Continue independent work and report what remains blocked through result_submit."
                                    } else {
                                        "Continue independent work. If the dependency blocks all remaining work, use dependency_handoff_checkpoint and end the turn after acceptance."
                                    };
                                    let prompt = format!("{status}\nDependency reference: {}. {next}", wait["wait_id"]);
                                    self.guided_prompt(&driver, TurnInput::Prompt(prompt.into()), &mut guidance, true).await?;
                                } else {
                                    if producer_unavailable || unresolved.is_some() && producer.is_none() {
                                        // The worker had a chance to act on the unavailable outcome.
                                        // Ordinary recovery can now use any blocker it retained.
                                        return Ok("turn_ended");
                                    }
                                    tokio::select! {
                                        _ = &mut dependency_changed => {},
                                        _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                                        _ = driver.process_exited() => return Ok("process_exited"),
                                        next = driver.coordinator_guidance(true) => {
                                            driver.forward_coordinator_guidance(next?).await?;
                                        },
                                        Some(message) = guidance.recv() => {
                                            self.guided_prompt(&driver, TurnInput::Guidance(message), &mut guidance, true).await?;
                                        }
                                    }
                                }
                            },
                            SessionWait::Ready => {
                                if let Some(turn) = driver.deliver_wait_with_shutdown(Some(shutdown.clone())).await?.and_then(|delivery| delivery.turn) {
                                    self.guided_prompt(&driver, TurnInput::Settled(turn), &mut guidance, is_worker).await?;
                                }
                            },
                            waiting @ (SessionWait::Open(_) | SessionWait::Command(_) | SessionWait::ExternalJob(_)) => {
                                let (retry, monitor, external_job) = match waiting {
                                    SessionWait::Open(retry) => (retry, None, false),
                                    SessionWait::Command(done) => (None, Some(done), false),
                                    SessionWait::ExternalJob(retry) => (Some(retry), None, true),
                                    _ => unreachable!(),
                                };
                                let command_wait = monitor.is_some();
                                #[cfg(test)]
                                if is_worker && !command_wait && !external_job {
                                    self.host.guidance_question_wait.notify_one();
                                }
                                tokio::select! {
                                    _ = &mut wake => {},
                                    _ = async move {
                                        if let Some(mut done) = monitor {
                                            let _ = done.wait_for(|settled| *settled).await;
                                        }
                                    }, if command_wait => {},
                                    _ = tokio::time::sleep(retry.unwrap_or_default()), if retry.is_some() => {},
                                    // A worker process that dies while its question is open is
                                    // noticed now, not when the answer arrives. The turn ends
                                    // and the exited process is settled; the lost-worker path
                                    // then replaces the assignment and retires its wait.
                                    _ = driver.process_exited(), if is_worker => return Ok("process_exited"),
                                    next = driver.coordinator_guidance(true), if is_worker && !external_job => {
                                        driver.forward_coordinator_guidance(next?).await?;
                                    },
                                    Some(message) = guidance.recv(), if !external_job => {
                                        self.guided_prompt(&driver, TurnInput::Guidance(message), &mut guidance, is_worker).await?;
                                    }
                                }
                            },
                            _ if is_worker => {
                                let next=tokio::select!{
                                    result=driver.command_continuation(handled_refusal, continuations < COMMAND_CONTINUATIONS)=>result?,
                                    _=driver.process_exited()=>return Ok("process_exited"),
                                };
                                if *shutdown.borrow() {
                                    return Err(CoreError::Refused("native_service_stopped"));
                                }
                                let Some((id,message))=next else {break;};
                                handled_refusal=id;
                                continuations+=1;
                                // A continuation shows the time spent, the context now
                                // and how many runtime continuations remain in this turn.
                                let mut now = limits.clone();
                                now.turn_elapsed = Some(delivered_at.elapsed().as_secs());
                                now.context = driver.observed_context().or(now.context);
                                now.continuations_left =
                                    Some(COMMAND_CONTINUATIONS.saturating_sub(continuations) as u64);
                                let message = turn_limits::attach(&message, &now);
                                self.guided_prompt(&driver, TurnInput::Prompt(message.into()), &mut guidance, true).await?;
                            }
                            _ => break,
                        }
                    }
                    Ok("turn_ended")
                } => result,
                _ = stop.changed() => Err(CoreError::Refused("native_service_stopped")),
                _ = cancelled.changed() => Err(CoreError::Refused("native_task_interrupted")),
                _ = worker_cancelled.changed() => Ok("owner_stopped"),
            }
        };
        // Always observe the owned wait, including prompt failure or service shutdown.
        if let Some(a) = &assignment {
            self.guidance.lock().await.remove(a);
        }
        let diagnostics = driver.diagnostics();
        let channel = driver.channel_id().to_owned();
        let retryable_prompt =
            matches!(&turn, Err(error) if error.code() == "native_turn_outcome_unknown");
        let prompt_failure = match &turn {
            Err(CoreError::PromptOutcomeUnknown(failure)) => Some(*failure),
            _ => None,
        };
        let settled = driver
            .shutdown_managed(retryable_prompt.then_some(&mut *attempt))
            .await;
        if settled.is_ok() {
            worker_done.send_replace(true);
        }
        // A service stop that terminated the engine before the service's own stop
        // signal arrived (systemd stops the bound engine scopes first) ends the turn
        // exactly as the stop does: a runtime restart, not a lost worker.
        let mut turn = turn;
        if is_worker {
            let cause = match &turn {
                Ok(cause) => *cause,
                Err(error) => error.code(),
            };
            let exit = diagnostics.snapshot().exit;
            if cause != "native_service_stopped"
                && service_stop_cause(cause, true) == "native_service_stopped"
                && Self::observed_service_stop(&mut stop, exit.as_deref()).await
            {
                turn = Err(CoreError::Refused("native_service_stopped"));
            }
        }
        if let Some(a) = assignment
            .as_ref()
            .filter(|_| attempt.refused_channel.is_none())
        {
            // Why this attempt ended, for the lost-worker path's classification.
            let cause = match &turn {
                Ok(cause) => *cause,
                Err(error) => error.code(),
            };
            if let Err(error) = self
                .record_worker_ending(
                    task,
                    a,
                    &channel,
                    cause,
                    prompt_failure,
                    diagnostics.snapshot(),
                )
                .await
            {
                eprintln!(
                    "workspace-service: the end of a worker attempt was not recorded ({})",
                    error.code()
                );
            }
        }
        if let Some(a) = assignment {
            self.host.worker_stops.lock().await.remove(&a);
        }
        settled?;
        if attempt.refused_channel.is_some() && !*worker_cancelled.borrow() {
            return Err(CoreError::Refused(LIMITED));
        }
        // Worker endings are consumed by the worker retry path. A coordinator
        // interruption instead reaches the task driver, unless the turn committed
        // a checkpoint (checked by `keep_committed_turn`).
        if let Err(e) = turn {
            if !is_worker
                || !matches!(
                    e.code(),
                    "native_turn_outcome_unknown" | "engine_authentication_required_before_work"
                )
            {
                return Err(e);
            }
        }
        Ok(TurnOutcome::Ordinary)
    }
    /// Whether the service is stopping, from what the runtime observes: its own stop
    /// watch, or an engine that ended on a termination signal ([`termination_exit`])
    /// while the user manager has queued the service's stop or restart, or just before
    /// the stop watch fires within [`SERVICE_STOP_GRACE`]. An engine terminated by
    /// anything else (a crash, an external kill with no stop following) is not. An engine
    /// adapter that handles SIGTERM itself exits cleanly (`exit:0`) in the middle of a
    /// turn, so a clean unprompted exit is checked against the same stop facts.
    async fn observed_service_stop(stop: &mut watch::Receiver<bool>, exit: Option<&str>) -> bool {
        if *stop.borrow_and_update() {
            return true;
        }
        if !termination_exit(exit) && exit != Some("exit:0") {
            return false;
        }
        let queued = crate::native_command_scope::service_stop_queued().await;
        let grace = if queued {
            SERVICE_STOP_GRACE_QUEUED
        } else {
            SERVICE_STOP_GRACE
        };
        // A closed watch means the runtime itself is going away.
        let stopped = tokio::time::timeout(grace, stop.wait_for(|stopped| *stopped))
            .await
            .is_ok();
        stopped || queued
    }
    /// Records that a worker start the service stop cut short ended as a runtime
    /// restart, when the start had already provisioned an attempt for the node.
    async fn record_start_stopped(&self, task: &str, assignment: &str) -> CoreResult<()> {
        let (t, a) = (task.to_owned(), assignment.to_owned());
        self.host
            .executor
            .write(move |db| {
                use rusqlite::OptionalExtension;
                let Some(attempt) = db
                    .query_row(
                        "SELECT p.attempt_id FROM delegation_provisioning p JOIN runtime_nodes n
                           ON n.task_id=p.task_id AND n.assignment_ref=p.idempotency_key
                         WHERE p.task_id=? AND p.idempotency_key=? AND n.result_json IS NULL
                           AND n.status IN ('running','failed')",
                        (&t, &a),
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                else {
                    return Ok(());
                };
                cortex_core::scheduler::retry::record_attempt_ending_tx(
                    db,
                    &t,
                    &a,
                    &attempt,
                    "native_service_stopped",
                    "runtime_restart",
                    &json!({"cause":"native_service_stopped","phase":"start"}),
                )?;
                Ok(())
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }
    /// Records why a worker attempt that has no accepted result ended
    /// (`scheduler::retry::record_attempt_ending_tx`): the turn's end as the runtime
    /// observed it, with any initiating prompt category separate from the engine's exit
    /// status or signal, transport close and short redacted stderr tail. A turn
    /// that ended after refused results is the attempt's own quality
    /// (`result_refused`), as is a degenerate one (`degenerate_turn`); a process that
    /// vanished without the model ending its turn is `worker_lost`; the owner's pause
    /// or stop is `owner_paused`, a service stop `runtime_restart`, a command sandbox
    /// that could not be prepared `sandbox_unavailable`.
    async fn record_worker_ending(
        &self,
        task: &str,
        assignment: &str,
        channel: &str,
        cause: &str,
        prompt_failure: Option<PromptFailure>,
        diagnostics: cortex_engine::engine::DiagnosticSnapshot,
    ) -> CoreResult<()> {
        let (t, a, ch, cause) = (
            task.to_owned(),
            assignment.to_owned(),
            channel.to_owned(),
            cause.to_owned(),
        );
        self.host
            .executor
            .write(move |db| {
                use rusqlite::OptionalExtension;
                let Some(attempt) = db
                    .query_row(
                        "SELECT attempt_id FROM trusted_channels WHERE task_id=? AND channel_id=?",
                        (&t, &ch),
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                else {
                    return Ok(());
                };
                let open: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND assignment_ref=?
                     AND result_json IS NULL AND status IN ('running','failed'))",
                    (&t, &a),
                    |r| r.get(0),
                )?;
                if !open {
                    return Ok(());
                }
                let mut facts = worker_ending_facts(db, &t, &ch, &attempt)?;
                facts["auth_replay_safe"] =
                    json!(cause == "engine_authentication_required_before_work");
                let class = worker_ending_class(&cause, &facts);
                let mut ending = facts;
                ending["cause"] = json!(cause);
                // Who ended an interrupted attempt: the owner's pause or stop, the
                // service stopping, or otherwise the runtime itself (a batch stopped for
                // recovery or a changed plan). Never the owner unless the owner acted.
                if let Some(origin) = interruption_origin(&cause, class) {
                    ending["origin"] = json!(origin);
                }
                if let Some(failure) = prompt_failure {
                    ending["prompt_failure"] = json!(failure.code());
                    if let PromptFailure::McpTransportClosed(reason) = failure {
                        ending["mcp_transport_close"] = json!(reason);
                    }
                }
                ending["exit"] = json!(diagnostics.exit);
                ending["exited_unprompted"] = json!(diagnostics.exited_unprompted);
                ending["transport_close"] = json!(diagnostics.transport_close);
                ending["stderr_bytes"] = json!(diagnostics.stderr_bytes);
                ending["stderr_tail"] = json!(stderr_tail(&diagnostics.stderr_tail));
                cortex_core::scheduler::retry::record_attempt_ending_tx(
                    db, &t, &a, &attempt, &cause, class, &ending,
                )?;
                Ok(())
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }
}

//! Native Start and command admission.
use super::*;

/// The coordinator route a Start begins on (see [`Runtime::start_route`]).
pub(crate) struct StartRoute {
    /// The task's Auto settings; the classified route is decided after Start.
    pub auto: Option<auto_route::AutoSettings>,
    pub route: SessionRoute,
    /// The pin to record with the task's start.
    pub pin: Option<Value>,
    /// The marks of the availability holds the pin was decided on; its write
    /// requires them unchanged (`None`: a manual choice, which no hold decided).
    pub decided_on: Option<Vec<i64>>,
}

/// The declared complexity of an automatic sprint member that has no route of its
/// own yet (its tasks were created when no listed route covered it).
fn unbound_sprint(settings: Option<&Value>) -> Option<&str> {
    let s = settings?;
    (s["sprintRoute"]["origin"] == "automatic" && s["model"].as_str().is_none_or(str::is_empty))
        .then(|| s["sprintRoute"]["complexity"].as_str())
        .flatten()
        .filter(|c| matches!(*c, "low" | "normal" | "high"))
}

impl Runtime {
    /// Adaptive Auto resolves first: its provisional pin is the safe target of an
    /// unclassified task, so a restart before classification finishes still has a
    /// route, and the admission job classifies and pins the final route before the
    /// first turn. An automatic sprint member with no route of its own is decided on
    /// its declared complexity. The manual choice (and its fallbacks, which can be
    /// stale or unavailable) is consulted only for a manual task; Auto or an automatic
    /// member with nothing selectable is refused with `auto_route_unavailable`.
    ///
    /// The route is chosen on the retained availability holds like every later
    /// automatic decision (they are global to the project, not to a task); the pin
    /// that follows is committed against them atomically. A failed read of the holds
    /// is not permission to route without them: Start fails instead of choosing on
    /// evidence it could not read. A provisional route that does not cover the
    /// requirement of an unassessed task still starts it (the task may be Light);
    /// it never runs, because its pin does not authorize it (`resolution_runs`).
    pub(crate) async fn start_route(&self, settings: Option<&Value>) -> CoreResult<StartRoute> {
        let auto = auto_route::settings(settings);
        let sprint = if auto.is_none() {
            unbound_sprint(settings)
        } else {
            None
        };
        let root = &self.host.root;
        let profile = settings.map_or(Value::Null, |s| s["profile"].clone());
        if auto.is_none() && sprint.is_none() {
            let (route, pin) = crate::native_routes::profile_scope::scoped(&profile, || {
                start_coordinator(&*self.routes, root, settings)
            })?;
            return Ok(StartRoute {
                auto,
                route,
                pin,
                decided_on: None,
            });
        }
        let (holds, marks) = self.read_holds().await?;
        let pin = match (&auto, sprint) {
            (Some(auto), _) => crate::native_routes::profile_scope::scoped(&profile, || {
                self.routes.auto_coordinator_pin_held(
                    root,
                    &crate::native_routes::auto_policy::Classification::fallback(
                        "classifier_unavailable",
                    )
                    .to_json(),
                    auto.strategy,
                    auto.adaptive,
                    "auto_provisional",
                    &holds,
                )
            })
            .ok()
            .flatten(),
            (None, Some(complexity)) => crate::native_routes::profile_scope::scoped(&profile, || {
                self.routes.sprint_coordinator_pin_held(root, complexity, &holds)
            })
            .ok()
            .flatten(),
            (None, None) => None,
        };
        // Auto is an explicit routing mode: never silently run the saved manual route
        // when its eligible pool is empty or currently held.
        let routed = pin.and_then(|pin| {
            self.routes
                .pinned_route(root, &pin, None)
                .ok()
                .map(|route| (route, pin))
        });
        let Some((route, pin)) = routed else {
            return Err(CoreError::Refused("auto_route_unavailable"));
        };
        Ok(StartRoute {
            auto,
            route,
            pin: Some(pin),
            decided_on: Some(marks),
        })
    }

    pub(crate) async fn start_queued(
        self: &Arc<Self>,
        project: String,
        request: Value,
        automatic: bool,
        expected: crate::machine::sprint_live::Expectation,
    ) -> io::Result<Value> {
        use cortex_core::workspace::NativeExecutionPolicy;
        if request["operation"] != "tasks.start" {
            return Err(failure("native_operation_unavailable"));
        }
        self.command_with_policy(
            project,
            request,
            None,
            automatic.then_some(NativeExecutionPolicy::AutomaticContinuation),
            Some(expected),
        )
        .await
    }
    /// Start a sprint's read-only planning task: bound in the Start transaction.
    pub(crate) async fn start_sprint_planning(
        self: &Arc<Self>,
        project: String,
        request: Value,
    ) -> io::Result<Value> {
        use cortex_core::workspace::NativeExecutionPolicy;
        if request["operation"] != "tasks.start" {
            return Err(failure("native_operation_unavailable"));
        }
        self.command_with_policy(
            project,
            request,
            None,
            Some(NativeExecutionPolicy::SprintPlanning),
            None,
        )
        .await
    }
    pub(crate) async fn client_command(
        self: &Arc<Self>,
        project: String,
        request: Value,
        client: Option<(String, Value, Option<cortex_core::input::Capture>)>,
    ) -> io::Result<Value> {
        self.command_with_policy(project, request, client, None, None)
            .await
    }
    async fn command_with_policy(
        self: &Arc<Self>,
        project: String,
        request: Value,
        client: Option<(String, Value, Option<cortex_core::input::Capture>)>,
        policy: Option<cortex_core::workspace::NativeExecutionPolicy>,
        queued: Option<crate::machine::sprint_live::Expectation>,
    ) -> io::Result<Value> {
        if *self.stop.borrow() {
            return Err(failure("service_stopping"));
        }
        let host = self.host.clone();
        let operation = request["operation"].as_str().unwrap_or("");
        if operation == "capabilities.get" {
            return capabilities();
        }
        if operation == "tasks.create" {
            return self.create_draft(project, request, None).await;
        }
        if matches!(operation, "decisions.list" | "decisions.get") {
            return self.decisions(project, request).await;
        }
        if operation == "decisions.answer" {
            return self.answer_command(project, request).await;
        }
        if operation == "reports.read" {
            let report = request["target"].as_str().unwrap_or("").to_owned();
            let cursor = request["cursor"].as_str().map(str::to_owned);
            let limit = request["limit"].as_u64().unwrap_or(4000).clamp(1, 4000) as usize;
            let value = host
                .executor
                .publication(move |store| {
                    cortex_core::workspace::read_report_page(
                        store,
                        &project,
                        &report,
                        cursor.as_deref(),
                        limit,
                    )
                })
                .map_err(err)?
                .await
                .map_err(|_| failure("native_host_closed"))?
                .map_err(err)?;
            return workspace_protocol::validate("ReportPage", &value)
                .map(|_| value)
                .map_err(|_| failure("invalid_report_page"));
        }
        if operation != "tasks.start" {
            return Err(failure("native_operation_unavailable"));
        }
        let _control = self.controls.lock().await;
        let replay_project = project.clone();
        let replay_request = request.clone();
        if let Some(receipt) = host
            .executor
            .publication({
                let check_replay = client.is_none() && queued.is_none();
                move |store| {
                    if !check_replay {
                        return Ok(None);
                    }
                    cortex_core::workspace::replay_native_start_with_policy(
                        store,
                        &replay_project,
                        &actor(),
                        &replay_request,
                        policy,
                    )
                }
            })
            .map_err(err)?
            .await
            .map_err(|_| failure("native_host_closed"))?
            .map_err(err)?
        {
            return Ok(receipt);
        }
        if client.is_none() {
            let project_id = project.clone();
            let target = request["target"].as_str().unwrap_or("").to_owned();
            let designation = host
                .executor
                .publication(move |store| {
                    store.read(|db| {
                        cortex_core::lifecycle::project_release::draft_designation(
                            db,
                            &project_id,
                            &target,
                        )
                    })
                })
                .map_err(err)?
                .await
                .map_err(|_| failure("native_host_closed"))?
                .map_err(err)?;
            if let Some(designation) = designation {
                crate::project_release_owner::validate_designation(
                    &host.root,
                    &project,
                    &designation,
                )
                .await
                .map_err(err)?;
            }
        }
        // Candidate parsing is deliberately not authorization. Refuse before admission/effects.
        // A desktop draft's saved model/effort is qualified exactly as its coordinator
        // turns will route it (`task_route`), never against the owner default alone.
        let saved = if client.is_none() {
            let (p, t) = (
                project.clone(),
                request["target"].as_str().unwrap_or("").to_owned(),
            );
            host.executor
                .publication(move |store| {
                    cortex_core::workspace::draft_settings(store, &p, &actor(), &t)
                })
                .map_err(err)?
                .await
                .map_err(|_| failure("native_host_closed"))?
                .map_err(err)?
        } else {
            None
        };
        // A task's own route never needs a resolvable owner default (incoming
        // clients carry their settings; a desktop draft its saved ones).
        let pin_settings = saved
            .clone()
            .or_else(|| client.as_ref().map(|(_, settings, _)| settings.clone()));
        // The route a Start (and a rework Start) begins on: Auto and an automatic
        // sprint member without a route are decided by the runtime's policy on the
        // retained holds, never by the saved manual choice (`start_route`).
        let StartRoute {
            auto,
            route: coordinator,
            pin,
            decided_on,
        } = self.start_route(pin_settings.as_ref()).await.map_err(err)?;
        let mut auto_attachments: Vec<(String, u64)> = Vec::new();
        if auto.is_some() {
            if client.is_none() {
                let (p, t) = (
                    project.clone(),
                    request["target"].as_str().unwrap_or("").to_owned(),
                );
                let files = host
                    .executor
                    .publication(move |store| {
                        cortex_core::workspace::draft_attachments(store, &p, &actor(), &t)
                    })
                    .map_err(err)?
                    .await
                    .map_err(|_| failure("native_host_closed"))?;
                // Unreadable attachments are unknown, which also rules out the fast path.
                auto_attachments = match files {
                    Ok(files) => files
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|f| {
                            (
                                f["name"].as_str().unwrap_or("file").to_owned(),
                                f["size"].as_u64().unwrap_or(0),
                            )
                        })
                        .collect(),
                    Err(_) => vec![("unknown".to_owned(), 0)],
                };
            }
        }
        let mut jobs = self.jobs.lock().await;
        if *self.stop.borrow() {
            return Err(failure("service_stopping"));
        }
        jobs.retain(|j| !j.is_finished());
        if jobs.len() >= 32 {
            return Err(failure("native_capacity_unavailable"));
        }
        // Own admission before awaiting SQLite. Losing a window/request must not
        // strand a committed Start or cause a retry to launch a second process.
        let (send, reply) = tokio::sync::oneshot::channel();
        let runtime = self.clone();
        jobs.push(tokio::spawn(async move {
            let maintenance = runtime.host.workspace_state.clone();
            let admitted = async {
                host.executor
                    .publication(move |store| {
                        let _guard = maintenance
                            .as_deref()
                            .map(crate::machine::maintenance::admission)
                            .transpose()
                            .map_err(|e| CoreError::Refused(e.code))?;
                        if client.is_none()
                            && cortex_core::workspace::draft_worktree_selected(
                                store, &project, &actor(), request["target"].as_str().unwrap_or(""),
                            )?
                        {
                            // Sprint planning stays in the project folder. Worktree starts
                            // recheck the sprint queue under the same guard as the Git effect.
                            if policy.is_some() && policy != Some(cortex_core::workspace::NativeExecutionPolicy::AutomaticContinuation) {
                                return Err(CoreError::Refused("native_worktree_unavailable"));
                            }
                            let state = maintenance.as_deref()
                                .ok_or(CoreError::Refused("native_worktree_unavailable"))?;
                            return crate::machine::start_worktree(store, state, &project, &actor(), &request, queued.as_ref(), policy);
                        }
                        let start = || cortex_core::workspace::start_native_input_with_policy(
                            store, &project, &actor(), &request,
                            client.as_ref().map(|(session, settings, _)| (session.as_str(), settings)),
                            client.as_ref().and_then(|(_, _, capture)| capture.as_ref()),
                            policy,
                        );
                        if let Some(state) = maintenance.as_deref() {
                            use crate::machine::pull_handoff as pull;
                            let root = store.key().checkout_root();
                            if pull::active(&pull::read(state, &project, root).map_err(|e| CoreError::Refused(e.code))?) {
                                return Err(CoreError::Refused("pull_resolution_active"));
                            }
                            crate::machine::task_rework::with_plain_start_guard(
                                state, &project, &request, queued.as_ref().map(|expected| (store, expected)),
                                |parallel| match parallel {
                                    Some(batch) => cortex_core::workspace::start_native_sprint_member(
                                        store, &project, &actor(), &request, policy, batch,
                                    ),
                                    None => start(),
                                },
                            )
                        } else if queued.is_some() {
                            Err(CoreError::Refused(crate::machine::sprint_live::STALE))
                        } else {
                            start()
                        }
                    })
                    .map_err(err)?
                    .await
                    .map_err(|_| failure("native_host_closed"))?
                    .map_err(err)
            }
            .await;
            match admitted {
                Err(error) => {
                    let _ = send.send(Err(error));
                }
                Ok(admitted) => {
                    if admitted["fresh"] != true {
                        let _ = send.send(Ok(admitted["receipt"].clone()));
                        return;
                    }
                    let task = admitted["task"].as_str().unwrap().to_owned();
                    let owner = OwnerEpoch {
                        owner: admitted["owner"]["owner"].as_str().unwrap().into(),
                        epoch: admitted["owner"]["epoch"].as_i64().unwrap(),
                    };
                    let goal = admitted["goal"].as_str().unwrap().to_owned();
                    // Pin the resolved coordinator route with the task's start. A
                    // provisional Auto pin is recorded only if the holds it was decided on
                    // are still the retained ones, compared in the write's own transaction;
                    // otherwise the task stays unpinned and the first checkpoint (or the
                    // classified pin below) decides on the holds the store has now.
                    if let Some(pin) = pin {
                        let t = task.clone();
                        if let Ok(reply) = runtime.host.executor.write(move |db| {
                            if let Some(marks) = &decided_on {
                                if crate::native_route_request::hold_marks(db)? != *marks {
                                    return Ok(());
                                }
                            }
                            cortex_core::lifecycle::event_tx(
                                db,
                                &t,
                                "NATIVE_COORDINATOR_ROUTE",
                                pin,
                            )?;
                            Ok(())
                        }) {
                            let _ = reply.await;
                        }
                    }
                    // Resolve the committed binding before preflight. On a lost
                    // checkout the driver handles recovery; never observe main for it.
                    if let Ok(checkout) = runtime.host.execution_checkout(&task, &owner).await {
                        crate::native_preflight::record(
                            &runtime.host.executor, &task, checkout.path(),
                        ).await;
                    }
                    match runtime.archive_fenced(&task, true).await {
                        Ok(false) => {}
                        Ok(true) => {
                            let _ = send.send(Err(failure("task_archived")));
                            return;
                        }
                        Err(error) => {
                            let _ = send.send(Err(err(error)));
                            return;
                        }
                    }
                    let (cancel, cancelled) = watch::channel(false);
                    let (done, finished) = watch::channel(false);
                    runtime.install_pump(task.clone(), cancel, finished).await;
                    let _ = send.send(Ok(admitted["receipt"].clone()));
                    // Classify (bounded, outside every lock and transaction) and pin the
                    // resolved route before the first coordinator turn opens a session.
                    let mut coordinator = coordinator;
                    if let Some(settings) = &auto {
                        // The settings generation the classification starts under: an
                        // owner edit during the wait is not overwritten by its result.
                        let generation = runtime.settings_generation(&task).await;
                        let classification =
                            runtime.classify_task(&goal, &auto_attachments).await;
                        if let Ok(generation) = generation {
                            if let Some(route) = runtime
                                .pin_auto_route(&task, settings, &classification, generation)
                                .await
                            {
                                coordinator = route;
                            }
                        }
                    }
                    if let Err(error) = runtime
                        .drive(&task, &owner, &goal, coordinator, cancelled.clone(), None)
                        .await
                    {
                        if *cancelled.borrow() || *runtime.stop.borrow() {
                            done.send_replace(true);
                            return;
                        }
                        runtime
                            .stop_after_error(&task, &owner, error, cancelled.clone())
                            .await;
                    }
                    runtime.driver_ended(&task, &cancelled).await;
                    done.send_replace(true);
                }
            }
        }));
        drop(jobs);
        reply
            .await
            .map_err(|_| failure("native_start_outcome_unknown"))?
    }
}

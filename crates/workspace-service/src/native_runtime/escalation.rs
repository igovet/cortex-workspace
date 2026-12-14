//! The coordinator's route checkpoint: the one place an Auto task's coordinator
//! route is resolved again or changed after its first resolution.
//!
//! It runs at the start of each coordinator turn, before the route is resolved,
//! so a route never changes inside a turn: the next turn opens a new engine
//! session on the new pin and receives the task state through the recovery
//! capsule and the session's context generation, exactly as after any other
//! session replacement. In this order the checkpoint can:
//! resolve a route for an Auto task that has none of its own (a manual task that
//! entered Auto, an unfinished first classification) or choose the first route
//! again under a changed strategy; apply an accepted coordinator request
//! (`coordinator_route_request`) after deciding it again against the task's
//! current settings, route and provider state; apply a runtime trigger (repeated
//! plan refusals, repeated failed verification, the no-stop ladder reaching
//! `escalate_route`, contradictory verified results); and move to another route
//! when the running one can no longer be selected (availability). The decision
//! itself is `RouteResolver::coordinator_escalation`; every change is recorded as
//! `NATIVE_COORDINATOR_ESCALATED` with its reason, which is both the durable route
//! pin and the escalation history the task view shows.
use super::*;
use crate::native_route_request as request;
use crate::native_routes::profile_scope;

/// Reported by a decision whose availability evidence changed before it could be
/// recorded; the checkpoint then reads the state again and decides again.
pub(super) const HOLDS_CHANGED: &str = "route_holds_changed";
/// Decisions the checkpoint makes in a row while holds keep changing under it. The
/// last change is left to the next checkpoint, which decides on the holds it finds.
pub(super) const CHECKPOINT_ATTEMPTS: usize = 3;

/// A decision input together with the marks of the availability holds in it.
struct Asked {
    ask: Value,
    marks: Vec<i64>,
}

/// What recording a decision found: only `Current` was written.
fn written(settled: request::Settled) -> CoreResult<bool> {
    match settled {
        request::Settled::Current => Ok(true),
        request::Settled::StateChanged => Ok(false),
        request::Settled::HoldsChanged => Err(CoreError::Refused(HOLDS_CHANGED)),
    }
}

impl Runtime {
    /// Apply what is due at this checkpoint. Best effort: a failure here never
    /// stops the turn, which then runs on the route the task already has.
    /// Returns a note for the coordinator's prompt when the route changed.
    pub(crate) async fn route_checkpoint(&self, task: &str) -> Option<String> {
        for _ in 0..CHECKPOINT_ATTEMPTS {
            match self.try_route_checkpoint(task).await {
                // An availability hold arrived while the decision was made: nothing
                // was recorded, so the state and the holds are read again.
                Err(CoreError::Refused(HOLDS_CHANGED)) => continue,
                other => return other.unwrap_or(None),
            }
        }
        None
    }

    async fn route_state(&self, task: &str) -> CoreResult<request::State> {
        let t = task.to_owned();
        self.host
            .executor
            .read(move |db| request::state(db, &t))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }

    async fn try_route_checkpoint(&self, task: &str) -> CoreResult<Option<String>> {
        let state = self.route_state(task).await?;
        if !state.auto {
            // An automatic sprint member is not classified: its route follows its declared
            // complexity, and only its availability is decided here.
            return match state.sprint.clone() {
                Some(_) => self.sprint_checkpoint(task, &state).await,
                None => Ok(None),
            };
        }
        // The task's own Auto resolution comes first: everything below decides on it.
        if !state.stale
            && (state.needs_resolution() || state.needs_reselection() || state.unrunnable())
        {
            return self.resolve_route(task, &state).await;
        }
        if let Some((id, pending)) = &state.pending {
            return self.apply_request(task, &state, *id, pending).await;
        }
        if let Some(trigger) = request::trigger(&state) {
            return self.apply_trigger(task, &state, trigger).await;
        }
        if state.resolution.is_object() && !state.stale {
            return self.apply_availability(task, &state).await;
        }
        Ok(None)
    }

    /// The decision input every automatic move shares: the task's current
    /// settings, the exact running route and the retained availability holds win
    /// over what the older resolution recorded.
    async fn ask_for(
        &self,
        state: &request::State,
        kind: &str,
        requested_by: &str,
        trigger: Value,
    ) -> CoreResult<Asked> {
        // The holds and their marks come from one read; the write that records the
        // decision requires the marks unchanged (`request::settled_tx`).
        let (holds, marks) = self.read_holds().await?;
        Ok(Asked {
            ask: json!({
                "resolution": state.resolution, "kind": kind, "target_tier": Value::Null,
                "evidence": 0, "prior_changes": state.prior_changes,
                "requested_by": requested_by, "trigger": trigger,
                "strategy": state.strategy.as_str(), "adaptive": state.adaptive,
                "route_id": state.route_id, "holds": holds,
            }),
            marks,
        })
    }

    /// The retained availability holds and their marks, from one read: the input
    /// every automatic decision of this checkpoint rests on.
    pub(crate) async fn read_holds(&self) -> CoreResult<(Vec<Value>, Vec<i64>)> {
        self.host
            .executor
            .read(|db| request::marked_holds(db))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }

    /// Resolve the route of an Auto task that has no resolution of its own, or
    /// choose its first route again under the task's current strategy. A task
    /// that entered Auto while running is classified now (bounded, outside every
    /// lock); a reselection reuses the stored classification. The choice is made
    /// on the same hold-bound input as an escalation (a route a retained hold
    /// applies to is never chosen) and is committed only if the task's settings
    /// and the holds are still the ones read here (a hold that appeared or expired
    /// meanwhile makes the checkpoint decide again).
    async fn resolve_route(
        &self,
        task: &str,
        state: &request::State,
    ) -> CoreResult<Option<String>> {
        use crate::native_routes::auto_policy::Classification;
        let reselect = !state.needs_resolution();
        let (classification, source) = if reselect {
            let classification = Classification::from_json(&state.resolution["classification"])
                .unwrap_or_else(|| Classification::fallback("classifier_invalid"));
            let source = match state.resolution["source"].as_str() {
                Some("auto_fallback") => "auto_fallback",
                _ => "auto",
            };
            (classification, source)
        } else {
            // With no automatic route to choose from, classifying would be wasted work.
            let probe = Classification::fallback("classifier_unavailable");
            if !matches!(
                profile_scope::scoped(&state.profile, || self.routes.auto_coordinator_pin(
                    &self.host.root,
                    &probe.to_json(),
                    state.strategy.as_str(),
                    state.adaptive,
                    "auto_provisional",
                )),
                Ok(Some(_))
            ) {
                return Ok(None);
            }
            let goal = self.task_goal(task).await?;
            // The attachments of a running task are not known here, which also rules
            // out the fast path: a wrong light guess on work already under way is not worth it.
            let classification = self.classify_task(&goal, &[("unknown".into(), 0)]).await;
            let source = auto_route::source_of(&classification);
            (classification, source)
        };
        let (holds, marks) = self.read_holds().await?;
        let pin = profile_scope::scoped(&state.profile, || {
            self.routes.auto_coordinator_resolution_held(
                &self.host.root,
                &classification.to_json(),
                state.strategy.as_str(),
                state.adaptive,
                source,
                &holds,
            )
        });
        let Ok(pin) = pin else {
            return Ok(None);
        };
        // A route that cannot run (no route is selectable, or the strongest one does
        // not cover the assessed requirement) is never started. A task with no running
        // resolution of its own (none, or a provisional one) records that decision, so
        // the classification is kept for the next attempt on current holds and the
        // provisional route loses its authority; a running route is left as it is.
        let runs = request::resolution_runs(&pin["resolution"])
            && pin["route_id"].is_string()
            && profile_scope::scoped(&state.profile, || {
                self.routes.pinned_route(&self.host.root, &pin, None)
            })
            .is_ok();
        if !runs {
            if !reselect {
                self.commit_held_pin(task, pin, state.settings_id, &marks)
                    .await?;
            }
            return Ok(None);
        }
        let changed = pin["route_id"].as_str() != state.route_id.as_deref()
            || pin["resolution"]["selection"]["effort"] != state.resolution["selection"]["effort"];
        let note = auto_route::route_note(&pin);
        if !self
            .commit_held_pin(task, pin, state.settings_id, &marks)
            .await?
        {
            return Ok(None);
        }
        Ok((changed || !reselect || state.unrunnable()).then_some(note))
    }

    /// Record a resolved pin if the task's settings are still the generation it was
    /// decided under and the availability holds are still the ones it was decided
    /// on: one transaction, the same guard as [`Self::record_escalation`].
    pub(super) async fn commit_held_pin(
        &self,
        task: &str,
        pin: Value,
        generation: i64,
        marks: &[i64],
    ) -> CoreResult<bool> {
        let (t, marks) = (task.to_owned(), marks.to_vec());
        self.host
            .executor
            .write(move |db| {
                if request::settings_generation(db, &t)? != generation {
                    return Ok(request::Settled::StateChanged);
                }
                if request::hold_marks(db)? != marks {
                    return Ok(request::Settled::HoldsChanged);
                }
                cortex_core::lifecycle::event_tx(db, &t, "NATIVE_COORDINATOR_ROUTE", pin)?;
                Ok(request::Settled::Current)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
            .and_then(written)
    }

    /// An accepted request. The coordinator asked on an earlier turn, so it is
    /// decided again now against the task's current settings, exact running route
    /// and provider state; only a request that still stands is applied, and one
    /// that does not is refused (which closes it) before availability is looked at.
    async fn apply_request(
        &self,
        task: &str,
        state: &request::State,
        event: i64,
        pending: &Value,
    ) -> CoreResult<Option<String>> {
        let detail = json!({"request_event":event,"request_key":pending["request_key"]});
        if !state.adaptive {
            self.refuse_route(task, "escalation_disabled", "runtime", detail, state, None)
                .await?;
            return Ok(None);
        }
        // A request is bound to the resolution it was decided on.
        if pending["resolution_event"]
            .as_i64()
            .is_some_and(|bound| bound != state.resolution_id)
        {
            return self
                .refuse_then_availability(task, "state_changed", detail, state, None)
                .await;
        }
        let Asked { mut ask, marks } = self
            .ask_for(
                state,
                pending["target"].as_str().unwrap_or("effort"),
                "coordinator",
                Value::Null,
            )
            .await?;
        ask["target_tier"] = pending["target_tier"].clone();
        ask["evidence"] = json!(pending["evidence"].as_array().map_or(0, Vec::len));
        let decided = match profile_scope::scoped(&state.profile, || {
            self.routes.coordinator_escalation(&self.host.root, &ask)
        }) {
            Ok(d) if d["accepted"] == true => d,
            other => {
                let code = match &other {
                    Ok(d) => d["code"]
                        .as_str()
                        .unwrap_or("no_sufficient_route")
                        .to_owned(),
                    Err(error) => error.code().to_owned(),
                };
                return self
                    .refuse_then_availability(task, &code, detail, state, Some(&marks))
                    .await;
            }
        };
        if profile_scope::scoped(&state.profile, || {
            self.routes
                .pinned_route(&self.host.root, &decided["pin"], None)
        })
        .is_err()
        {
            return self
                .refuse_then_availability(task, "route_unavailable", detail, state, Some(&marks))
                .await;
        }
        let record = escalation_record(
            &decided,
            "request",
            "coordinator",
            pending["reason"].as_str().unwrap_or_default(),
            &pending["evidence"],
            Some(event),
        );
        // Recorded only if the task is still in the state, and the holds are still
        // the ones, this was decided on.
        if !self
            .record_escalation(task, record.clone(), state, &marks)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(handoff_note(&record)))
    }

    /// Close an accepted request with a runtime refusal and then look at
    /// availability. Writing the refusal moves the task state (the request is no
    /// longer pending and the trigger counters restart), so the availability move
    /// is decided on the state the refusal produced, never on the one read before
    /// it: a stale basis would make every availability record look like a state
    /// change and the fallback would be dropped. When the refusal itself was not
    /// recorded (the state moved) the next checkpoint decides on the new state.
    async fn refuse_then_availability(
        &self,
        task: &str,
        code: &str,
        detail: Value,
        state: &request::State,
        marks: Option<&[i64]>,
    ) -> CoreResult<Option<String>> {
        if !self
            .refuse_route(task, code, "runtime", detail, state, marks)
            .await?
        {
            return Ok(None);
        }
        let fresh = self.route_state(task).await?;
        if !fresh.auto || fresh.stale || !fresh.resolution.is_object() {
            return Ok(None);
        }
        self.apply_availability(task, &fresh).await
    }

    /// A runtime trigger asks for one step up (a higher effort of the same
    /// model when that suffices, else the cheapest more capable pair).
    async fn apply_trigger(
        &self,
        task: &str,
        state: &request::State,
        trigger: &'static str,
    ) -> CoreResult<Option<String>> {
        let Asked { ask, marks } = self
            .ask_for(state, "step", "runtime", json!(trigger))
            .await?;
        // The contradiction a trigger answers is named in what it records, so the
        // same contradiction never triggers twice.
        let mut detail = json!({"trigger":trigger});
        if trigger == "contradictory_results" {
            detail["contradiction"] = json!(state.contradiction);
        }
        let decision = profile_scope::scoped(&state.profile, || {
            self.routes.coordinator_escalation(&self.host.root, &ask)
        });
        let decided = match decision {
            Ok(d) if d["accepted"] == true => d,
            other => {
                let code = match &other {
                    Ok(d) => d["code"]
                        .as_str()
                        .unwrap_or("no_sufficient_route")
                        .to_owned(),
                    Err(error) => error.code().to_owned(),
                };
                self.refuse_route(task, &code, "runtime", detail, state, Some(&marks))
                    .await?;
                return Ok(None);
            }
        };
        if profile_scope::scoped(&state.profile, || {
            self.routes
                .pinned_route(&self.host.root, &decided["pin"], None)
        })
        .is_err()
        {
            self.refuse_route(
                task,
                "route_unavailable",
                "runtime",
                detail,
                state,
                Some(&marks),
            )
            .await?;
            return Ok(None);
        }
        let reason = format!("Runtime trigger: {}.", trigger.replace('_', " "));
        let mut record = escalation_record(&decided, trigger, "runtime", &reason, &json!([]), None);
        if trigger == "contradictory_results" {
            record["contradiction"] = json!(state.contradiction);
        }
        if !self
            .record_escalation(task, record.clone(), state, &marks)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(handoff_note(&record)))
    }

    /// The running route can no longer be selected (its provider is exhausted,
    /// a retained hold applies to it, or it left the coordinator list): the
    /// cheapest route that keeps the same requirement takes over, with no tier
    /// increase. When no allowed route meets the unchanged requirement the
    /// route stays and the gap is recorded, never a weaker route.
    async fn apply_availability(
        &self,
        task: &str,
        state: &request::State,
    ) -> CoreResult<Option<String>> {
        let Asked { ask, marks } = self
            .ask_for(state, "availability", "runtime", json!("availability"))
            .await?;
        let Ok(decided) = profile_scope::scoped(&state.profile, || {
            self.routes.coordinator_escalation(&self.host.root, &ask)
        }) else {
            return Ok(None);
        };
        if decided["accepted"] != true {
            // `route_available` and every other refusal leave the route as it is. A
            // missing adequate fallback is worth recording; it does not restart the
            // trigger counters (that is what a `runtime` refusal does).
            if decided["code"] == "no_adequate_fallback" {
                self.refuse_route(
                    task,
                    "no_adequate_fallback",
                    "runtime_availability",
                    json!({}),
                    state,
                    Some(&marks),
                )
                .await?;
            }
            return Ok(None);
        }
        if profile_scope::scoped(&state.profile, || {
            self.routes
                .pinned_route(&self.host.root, &decided["pin"], None)
        })
        .is_err()
        {
            return Ok(None);
        }
        let record = escalation_record(
            &decided,
            "availability",
            "runtime",
            "The running route is no longer available.",
            &json!([]),
            None,
        );
        if !self
            .record_escalation(task, record.clone(), state, &marks)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(handoff_note(&record)))
    }

    /// Record an accepted move, but only if the task is still in the state the
    /// decision was made on and the availability holds are still the ones it was
    /// made on: the check and the write share one transaction, so an owner
    /// settings change, a newer resolution or a closed request that landed while
    /// the decision was made wins, and nothing is recorded (`false`). The next
    /// checkpoint then decides on the new state. A hold that appeared or expired
    /// meanwhile is availability evidence the decision never saw (it could pin the
    /// route that just became unavailable): nothing is recorded and the checkpoint
    /// decides again on the holds the store has now (`Err(route_holds_changed)`).
    async fn record_escalation(
        &self,
        task: &str,
        record: Value,
        seen: &request::State,
        marks: &[i64],
    ) -> CoreResult<bool> {
        let (t, seen, marks) = (task.to_owned(), seen.clone(), marks.to_vec());
        self.host
            .executor
            .write(move |db| {
                let settled = request::settled_tx(db, &t, &seen, Some(&marks))?;
                if settled != request::Settled::Current {
                    return Ok(settled);
                }
                cortex_core::lifecycle::event_tx(db, &t, request::ESCALATED, record)?;
                Ok(settled)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
            .and_then(written)
    }

    /// Record a runtime refusal under the same guard as `record_escalation`. A
    /// refusal decided on provider state (`marks`) rests on the same holds; one
    /// that is not (`None`) needs only the task state.
    async fn refuse_route(
        &self,
        task: &str,
        code: &str,
        requested_by: &str,
        detail: Value,
        seen: &request::State,
        marks: Option<&[i64]>,
    ) -> CoreResult<bool> {
        let (t, code, by, seen, marks) = (
            task.to_owned(),
            code.to_owned(),
            requested_by.to_owned(),
            seen.clone(),
            marks.map(<[i64]>::to_vec),
        );
        self.host
            .executor
            .write(move |db| {
                let settled = request::settled_tx(db, &t, &seen, marks.as_deref())?;
                if settled != request::Settled::Current {
                    return Ok(settled);
                }
                request::refuse_tx(db, &t, &code, &by, detail)?;
                Ok(settled)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
            .and_then(written)
    }
}

/// What the shared availability decision found for a coordinator route that cannot
/// run now (see [`Runtime::recover_auto_route`]).
pub(super) enum Recovery {
    /// The task is neither an Auto task with a resolution of its own nor an
    /// automatic sprint member: its manual behavior (and the legacy alternate) applies.
    NotAuto,
    /// The route the decision pinned (recorded as an availability move).
    Moved(SessionRoute),
    /// No allowed route keeps the requirement: the task stops with an explicit
    /// reason instead of running on a weaker or unfiltered substitute.
    Stopped,
}

enum Step {
    Moved(SessionRoute),
    Stopped,
    /// The task state moved while the decision was made: decide again.
    Again,
}

/// The availability hold of one route that failed or was ruled out, as the
/// decision reads the retained holds. It is local to the decision (never stored):
/// a provider-level cause (authentication, an unavailable provider) rules out the
/// whole connection, any other (a degenerate model, a reassignment) only the model.
///
/// `None` when the reason only reports what the retained holds and the observed
/// quota already say (`engine_unavailable`, `engine_quota_exhausted`: a hold or
/// an exhausted plan applied to the route when the health of the running route was
/// checked). The decision reads those holds with their own scope, so a hold on one
/// model never becomes an exclusion of the whole account here; only a failure
/// observed at the provider itself (authentication, an unreachable connection)
/// rules out the connection.
fn excluded_hold(route: &SessionRoute, reason: &str) -> Option<Value> {
    if matches!(reason, "engine_unavailable" | "engine_quota_exhausted") {
        return None;
    }
    let authentication = matches!(reason, "authentication" | "engine_authentication_required");
    let provider = authentication || cortex_core::lifecycle::automatic::route_blocked(reason);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    Some(json!({
        "connection_id": route.connection,
        "engine": route.launch.engine.name(),
        "model": if provider { Value::Null } else { json!(route.model) },
        "reason": if authentication { "engine_authentication_required" } else { "route_failure" },
        "observed_at_ms": now,
    }))
}

impl Runtime {
    /// An Auto coordinator route that cannot run (it failed authentication before
    /// work, was ruled out as degenerate, or its pin no longer resolves) moves
    /// through the same availability decision as the checkpoint: the retained holds
    /// (plus `excluded`, the route that just failed) are filtered first, the
    /// requirement recorded with the running route is kept as the capability floor,
    /// and the cheapest sufficient pair takes over. The pin is recorded against the
    /// task state and holds it was decided on. A task with no Auto resolution is
    /// [`Recovery::NotAuto`]; one with no adequate route is [`Recovery::Stopped`].
    pub(super) async fn recover_auto_route(
        &self,
        task: &str,
        excluded: Option<(&SessionRoute, &str)>,
    ) -> CoreResult<Recovery> {
        for _ in 0..CHECKPOINT_ATTEMPTS {
            let state = self.route_state(task).await?;
            if !state.auto && state.sprint.is_some() {
                match self.sprint_step(task, &state, excluded).await {
                    Ok((Step::Moved(route), _)) => return Ok(Recovery::Moved(route)),
                    Ok((Step::Stopped, _)) => return Ok(Recovery::Stopped),
                    Ok((Step::Again, _)) | Err(CoreError::Refused(HOLDS_CHANGED)) => continue,
                    Err(error) => return Err(error),
                }
            }
            if !state.auto || state.stale {
                return Ok(Recovery::NotAuto);
            }
            // An Auto task whose resolution names no route that may run (none was
            // recorded, or none covered the requirement) is not a manual task: there is
            // no running route to replace, and no manual alternate takes its place.
            // The checkpoint decides it again on current holds; until then it stops.
            if !state.resolution.is_object() || state.unrunnable() {
                return Ok(Recovery::Stopped);
            }
            match self.recover_step(task, &state, excluded).await {
                Ok(Step::Moved(route)) => return Ok(Recovery::Moved(route)),
                Ok(Step::Stopped) => return Ok(Recovery::Stopped),
                Ok(Step::Again) | Err(CoreError::Refused(HOLDS_CHANGED)) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(Recovery::Stopped)
    }

    /// [`Self::recover_auto_route`] for a route whose stored pin no longer
    /// resolves, for callers outside this module: `Some` is the route the decision
    /// pinned, `None` a task that is not Auto, and an Auto task with no adequate
    /// route is refused (`auto_route_unavailable`) rather than given a manual substitute.
    pub(crate) async fn recover_unresolvable_auto_pin(
        &self,
        task: &str,
    ) -> CoreResult<Option<SessionRoute>> {
        match self.recover_auto_route(task, None).await? {
            Recovery::NotAuto => Ok(None),
            Recovery::Moved(route) => Ok(Some(route)),
            Recovery::Stopped => Err(CoreError::Refused("auto_route_unavailable")),
        }
    }

    /// The checkpoint of an automatic sprint member: when the route it runs on can no
    /// longer be selected (a retained availability hold or exhausted quota applies to
    /// it) it moves, before the turn, to the cheapest allowed route that still covers
    /// its declared complexity. With none, the route stays and the turn refuses it with
    /// its own typed reason; the member never runs on a weaker substitute.
    async fn sprint_checkpoint(
        &self,
        task: &str,
        state: &request::State,
    ) -> CoreResult<Option<String>> {
        // A route that cannot be loaded at all is replaced when the turn resolves it
        // (`coordinator_route`), through the same decision.
        let running = match self.stored_coordinator_route(task, None).await {
            Ok(route) => Some(route),
            // A member that kept its declared complexity but got no route when its
            // tasks were created has none of the runtime's yet: it is decided now, on
            // the holds in force, and with no covering route it stays stopped.
            Err(error) if error.code() == "auto_route_unavailable" => None,
            Err(_) => return Ok(None),
        };
        if let Some(running) = &running {
            let (holds, _) = self.read_holds().await?;
            let blocked = profile_scope::scoped(&state.profile, || {
                self.routes
                    .automatic_coordinator_health_held(&self.host.root, running, &holds)
            })
            .err()
            .is_some_and(|e| cortex_core::lifecycle::automatic::route_blocked(e.code()));
            if !blocked {
                return Ok(None);
            }
        }
        Ok(self
            .sprint_step(
                task,
                state,
                running.as_ref().map(|route| (route, "route_unavailable")),
            )
            .await?
            .1)
    }

    /// One availability decision of an automatic sprint member: the declared
    /// complexity is the capability floor (`sprint_coordinator_pin_held`), the retained
    /// holds (plus `excluded`, the route that just failed) are filtered first, and the
    /// pin is recorded against the task state and holds it was decided on. The note is
    /// the coordinator's handoff paragraph for a recorded move.
    async fn sprint_step(
        &self,
        task: &str,
        state: &request::State,
        excluded: Option<(&SessionRoute, &str)>,
    ) -> CoreResult<(Step, Option<String>)> {
        let Some(complexity) = state.sprint.as_deref() else {
            return Ok((Step::Stopped, None));
        };
        let (mut holds, marks) = self.read_holds().await?;
        if let Some(hold) = excluded.and_then(|(route, reason)| excluded_hold(route, reason)) {
            holds.push(hold);
        }
        let Ok(Some(pin)) = profile_scope::scoped(&state.profile, || {
            self.routes
                .sprint_coordinator_pin_held(&self.host.root, complexity, &holds)
        }) else {
            return Ok((Step::Stopped, None));
        };
        let Ok(route) = profile_scope::scoped(&state.profile, || {
            self.routes.pinned_route(&self.host.root, &pin, None)
        }) else {
            return Ok((Step::Stopped, None));
        };
        let selection = &pin["resolution"]["selection"];
        let decided = json!({
            "kind": "availability",
            "pin": pin,
            "from": excluded.map_or(Value::Null, |(r, _)| json!({
                "model": r.model, "effort": r.parameters.get("thought_level")})),
            "to": {"engine": selection["engine"], "model": selection["model"],
                "connection": route.connection, "effort": selection["effort"]},
            "capability": Value::Null,
        });
        let record = escalation_record(
            &decided,
            "availability",
            "runtime",
            "The sprint member's route could not be used.",
            &json!([]),
            None,
        );
        if !self
            .record_escalation(task, record.clone(), state, &marks)
            .await?
        {
            return Ok((Step::Again, None));
        }
        Ok((Step::Moved(route), Some(handoff_note(&record))))
    }

    async fn recover_step(
        &self,
        task: &str,
        state: &request::State,
        excluded: Option<(&SessionRoute, &str)>,
    ) -> CoreResult<Step> {
        let Asked { mut ask, marks } = self
            .ask_for(state, "availability", "runtime", json!("availability"))
            .await?;
        if let (Some(hold), Some(holds)) = (
            excluded.and_then(|(route, reason)| excluded_hold(route, reason)),
            ask["holds"].as_array_mut(),
        ) {
            holds.push(hold);
        }
        let decided = match profile_scope::scoped(&state.profile, || {
            self.routes.coordinator_escalation(&self.host.root, &ask)
        }) {
            Ok(decided) if decided["accepted"] == true => decided,
            Ok(decided) => {
                // The gap is recorded; it does not restart the trigger counters.
                if decided["code"] == "no_adequate_fallback"
                    && !self
                        .refuse_route(
                            task,
                            "no_adequate_fallback",
                            "runtime_availability",
                            json!({}),
                            state,
                            Some(&marks),
                        )
                        .await?
                {
                    return Ok(Step::Again);
                }
                return Ok(Step::Stopped);
            }
            Err(_) => return Ok(Step::Stopped),
        };
        let Ok(route) = profile_scope::scoped(&state.profile, || {
            self.routes
                .pinned_route(&self.host.root, &decided["pin"], None)
        }) else {
            return Ok(Step::Stopped);
        };
        let record = escalation_record(
            &decided,
            "availability",
            "runtime",
            "The running route could not be used.",
            &json!([]),
            None,
        );
        if !self.record_escalation(task, record, state, &marks).await? {
            return Ok(Step::Again);
        }
        Ok(Step::Moved(route))
    }
}

/// The `NATIVE_COORDINATOR_ESCALATED` record of one accepted decision: the pin
/// (route and resolution), what changed and why. `auto` marks it as a runtime
/// escalation of an Auto task, which outlives a later settings edit.
fn escalation_record(
    decided: &Value,
    trigger: &str,
    requested_by: &str,
    reason: &str,
    evidence: &Value,
    request_event: Option<i64>,
) -> Value {
    json!({
        "auto": true,
        "kind": decided["kind"],
        "trigger": trigger,
        "requested_by": requested_by,
        "reason": reason.chars().take(1000).collect::<String>(),
        "evidence": evidence,
        "request_event": request_event,
        "pin": decided["pin"],
        "from": decided["from"],
        "to": decided["to"],
        "capability": decided["capability"],
    })
}

/// The one paragraph a coordinator turn receives after its route moved. The task
/// state itself arrives through the retained-state recovery capsule.
fn handoff_note(record: &Value) -> String {
    let label = |side: &Value| {
        let model = side["model"].as_str().unwrap_or("the previous model");
        match side["effort"].as_str() {
            Some(effort) => format!("{model} at {effort} effort"),
            None => model.to_owned(),
        }
    };
    let why = match record["kind"].as_str() {
        Some("availability") => "the previous route was no longer available".to_owned(),
        _ => format!(
            "{} ({})",
            record["reason"].as_str().unwrap_or("escalation"),
            record["requested_by"].as_str().unwrap_or("runtime")
        ),
    };
    // A first route of a member that had none (nothing was running before it).
    if record["from"]["model"].is_null() {
        return format!(
            "Runtime route selection ({}): this coordinator now runs on {}. You start from the retained task state; continue from it and do not repeat finished work.",
            record["kind"].as_str().unwrap_or("availability"),
            label(&record["to"]),
        );
    }
    format!(
        "Runtime route change ({}): this coordinator moved from {} to {} because {}. You start from the retained task state; continue from it and do not repeat finished work.",
        record["kind"].as_str().unwrap_or("escalation"),
        label(&record["from"]),
        label(&record["to"]),
        why
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_is_the_pin_plus_its_reason_and_marks_an_auto_escalation() {
        let decided = json!({"accepted":true,"kind":"effort",
            "pin":{"route_id":"xr_a","parameters":{"thought_level":"xhigh"},"resolution":{"source":"escalation"}},
            "from":{"model":"sol","effort":"high"},"to":{"model":"sol","effort":"xhigh"},
            "capability":{"from":6,"to":7}});
        let record = escalation_record(
            &decided,
            "request",
            "coordinator",
            "Wider than described.",
            &json!(["r_0123456789ab"]),
            Some(41),
        );
        assert_eq!(record["auto"], true);
        assert_eq!(record["pin"]["route_id"], "xr_a");
        assert_eq!(record["kind"], "effort");
        assert_eq!(record["request_event"], 41);
        assert_eq!(record["evidence"], json!(["r_0123456789ab"]));
        let note = handoff_note(&record);
        assert!(
            note.contains("sol at high effort to sol at xhigh effort"),
            "{note}"
        );
        assert!(note.contains("Wider than described."), "{note}");
        assert!(note.contains("do not repeat finished work"), "{note}");
    }

    #[test]
    fn an_availability_move_names_the_availability_not_a_reason_of_the_model() {
        let decided = json!({"accepted":true,"kind":"availability","pin":{"route_id":"xr_b"},
            "from":{"model":"sol","effort":"high"},"to":{"model":"sonnet","effort":"high"},
            "capability":{"from":0,"to":6}});
        let record = escalation_record(&decided, "availability", "runtime", "x", &json!([]), None);
        let note = handoff_note(&record);
        assert!(note.contains("no longer available"), "{note}");
        assert!(note.contains("sonnet at high effort"), "{note}");
        assert!(record["request_event"].is_null());
    }

    #[test]
    fn a_long_reason_is_bounded() {
        let decided = json!({"kind":"model","pin":{}, "from":{}, "to":{}, "capability":{}});
        let record = escalation_record(
            &decided,
            "request",
            "coordinator",
            &"x".repeat(5000),
            &json!([]),
            None,
        );
        assert_eq!(record["reason"].as_str().unwrap().chars().count(), 1000);
    }
}

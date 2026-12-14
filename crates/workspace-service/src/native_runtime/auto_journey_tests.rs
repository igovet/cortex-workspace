//! Scripted journeys of an Auto task's coordinator route through the real
//! runtime: the checkpoint, the admission path and the store. Only the route
//! provider is scripted (`Scripted`): it names a route after the strategy and
//! the resolution that asked for it, so a test can tell which resolution the
//! next coordinator session would run on (`Fixture::model`). No engine runs.
use super::*;
use crate::native_routes::auto_policy::Classification;
use cortex_engine::environment::{EngineKind, LaunchSpec};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const TASK: &str = "t";

/// The route provider of the journeys. The default (manual) route is a model
/// named `xr_manual`; an automatic pin of strategy `s` and resolution number `n`
/// is the route `xr_{s}_{n}`.
struct Scripted {
    executor: std::sync::Mutex<Option<Arc<cortex_core::store::executor::StoreExecutor>>>,
    /// The owner's default route resolves (false: it is stale or unavailable).
    default_route: AtomicBool,
    /// Numbers the automatic resolutions (a provisional probe is number 0).
    resolutions: AtomicUsize,
    /// Every escalation decision asked for.
    asks: std::sync::Mutex<Vec<Value>>,
    /// The reply to the next escalation decision.
    decision: std::sync::Mutex<Value>,
    /// A settings event the owner writes while an escalation is being decided.
    during: std::sync::Mutex<Option<Value>>,
    /// An availability hold (`ROUTE_UNAVAILABLE`) recorded while an escalation is
    /// being decided, with the reply to the decision made afterwards.
    hold_during: std::sync::Mutex<Option<(Value, Value)>>,
    /// Replies to the next escalation decisions, in order, before `decision` applies.
    queued: std::sync::Mutex<Vec<Value>>,
    /// The holds every held automatic resolution was asked with.
    pin_holds: std::sync::Mutex<Vec<Vec<Value>>>,
    /// An availability hold recorded while an automatic resolution is being decided.
    hold_during_pin: std::sync::Mutex<Option<Value>>,
    /// Route ids a pin can no longer resolve to (removed from the allowed pool).
    unresolvable: std::sync::Mutex<Vec<String>>,
    /// Simulates an empty Auto pool while the saved manual route remains usable.
    auto_route_unavailable: AtomicBool,
    /// Models a retained availability hold applies to (the health check refuses them).
    held_models: std::sync::Mutex<Vec<String>>,
    /// Every automatic sprint decision asked for: the declared complexity and the holds.
    sprint_calls: std::sync::Mutex<Vec<(String, Vec<Value>)>>,
    /// A route covering the declared complexity is available to a sprint member.
    sprint_sufficient: AtomicBool,
    /// The provisional (unassessed) pin names a route that does not cover its requirement.
    provisional_insufficient: AtomicBool,
    /// The classified pin names a route that does not cover the assessed requirement.
    classified_insufficient: AtomicBool,
    /// No route is selectable once the task is classified (the provisional one was).
    classified_none: AtomicBool,
}

impl Scripted {
    fn new(default_route: bool) -> Self {
        Self {
            executor: std::sync::Mutex::new(None),
            default_route: AtomicBool::new(default_route),
            resolutions: AtomicUsize::new(0),
            asks: std::sync::Mutex::new(Vec::new()),
            decision: std::sync::Mutex::new(json!({"accepted":false,"code":"route_available"})),
            during: std::sync::Mutex::new(None),
            hold_during: std::sync::Mutex::new(None),
            queued: std::sync::Mutex::new(Vec::new()),
            pin_holds: std::sync::Mutex::new(Vec::new()),
            hold_during_pin: std::sync::Mutex::new(None),
            unresolvable: std::sync::Mutex::new(Vec::new()),
            auto_route_unavailable: AtomicBool::new(false),
            held_models: std::sync::Mutex::new(Vec::new()),
            sprint_calls: std::sync::Mutex::new(Vec::new()),
            sprint_sufficient: AtomicBool::new(true),
            provisional_insufficient: AtomicBool::new(false),
            classified_insufficient: AtomicBool::new(false),
            classified_none: AtomicBool::new(false),
        }
    }

    /// The automatic pin of one resolution. `viable`: the resolution was made on
    /// retained holds, which took the strategy's preferred route out of the pool, so
    /// a viable replacement (`..._viable`) is the route it names.
    fn make_pin(
        &self,
        classification: &Value,
        strategy: &str,
        adaptive: bool,
        source: &str,
        viable: bool,
    ) -> Option<Value> {
        let n = if source == "auto_provisional" {
            0
        } else {
            self.resolutions.fetch_add(1, Ordering::SeqCst) + 1
        };
        let route_id = if viable {
            format!("xr_{strategy}_{n}_viable")
        } else {
            format!("xr_{strategy}_{n}")
        };
        let covers = !if source == "auto_provisional" {
            self.provisional_insufficient.load(Ordering::SeqCst)
        } else {
            self.classified_insufficient.load(Ordering::SeqCst)
        };
        Some(json!({
            "route_id": route_id, "parameters": {"thought_level":"high"},
            "resolution": {"source":source,"strategy":strategy,"adaptive_escalation":adaptive,
                "classification":classification,
                "difficulty":{"tier":"standard","composite":2.0,"required_capability":4},
                "selection":{"engine":"codex-acp","model":route_id,"effort":"high","required":4,
                    "covers":covers,"sufficient":covers}},
        }))
    }
}

fn session(root: &Path, model: &str) -> SessionRoute {
    SessionRoute {
        launch: LaunchSpec {
            engine: EngineKind::Codex,
            executable: "/bin/false".into(),
            args: vec![],
            cwd: root.into(),
            native_home: root.into(),
            credential_directory: root.into(),
            base_environment: BTreeMap::new(),
            codex_launcher: None,
            confinement: None,
        },
        relay: "/bin/false".into(),
        broker_parent: root.join(if workspace_protocol::channel::current().is_dev() {
            ".cortex-dev"
        } else {
            ".cortex"
        }),
        connection: "fixture".into(),
        connection_limit: 4,
        model: model.into(),
        parameters: BTreeMap::new(),
        instructions: "No-paid fixture.".into(),
        deadline: Duration::from_secs(2),
    }
}

impl NativeRoutes for Scripted {
    fn pin_profile_settings(&self, settings: &mut Value) -> CoreResult<()> {
        if settings["profile"]["id"] == "team" && settings["profile"]["digest"].is_null() {
            settings["profile"]["digest"] = json!("a".repeat(64));
        }
        Ok(())
    }

    fn fallback_coordinator(&self, root: &Path, stored: &Value) -> CoreResult<SessionRoute> {
        if stored["profile"]["id"] == "team" && stored["model"] == "xr_old" {
            return Ok(session(root, "xr_team"));
        }
        self.route(root, "orchestrator")
    }

    fn route(&self, root: &Path, _: &str) -> CoreResult<SessionRoute> {
        if self.default_route.load(Ordering::SeqCst) {
            Ok(session(root, "xr_manual"))
        } else {
            Err(CoreError::Refused("native_route_authorization_unavailable"))
        }
    }

    fn auto_coordinator_pin(
        &self,
        _root: &Path,
        classification: &Value,
        strategy: &str,
        adaptive: bool,
        source: &str,
    ) -> CoreResult<Option<Value>> {
        if self.auto_route_unavailable.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(self.make_pin(classification, strategy, adaptive, source, false))
    }

    fn auto_coordinator_pin_held(
        &self,
        _root: &Path,
        classification: &Value,
        strategy: &str,
        adaptive: bool,
        source: &str,
        holds: &[Value],
    ) -> CoreResult<Option<Value>> {
        self.pin_holds.lock().unwrap().push(holds.to_vec());
        if self.auto_route_unavailable.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if source != "auto_provisional" && self.classified_none.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // A provider hold lands while the resolution is being decided.
        if let Some(hold) = self.hold_during_pin.lock().unwrap().take() {
            let executor = self.executor.lock().unwrap().clone().expect("executor");
            let receipt = executor
                .write(move |db| {
                    cortex_core::lifecycle::event_tx(db, TASK, "ROUTE_UNAVAILABLE", hold)?;
                    Ok(())
                })
                .unwrap();
            std::thread::spawn(move || receipt.blocking_recv())
                .join()
                .unwrap()
                .unwrap()
                .unwrap();
        }
        Ok(self.make_pin(
            classification,
            strategy,
            adaptive,
            source,
            !holds.is_empty(),
        ))
    }

    fn automatic_coordinator_health_held(
        &self,
        _root: &Path,
        route: &SessionRoute,
        _holds: &[Value],
    ) -> CoreResult<()> {
        if self
            .held_models
            .lock()
            .unwrap()
            .iter()
            .any(|m| *m == route.model)
        {
            return Err(CoreError::Refused("engine_unavailable"));
        }
        Ok(())
    }

    fn sprint_coordinator_pin_held(
        &self,
        _root: &Path,
        complexity: &str,
        holds: &[Value],
    ) -> CoreResult<Option<Value>> {
        self.sprint_calls
            .lock()
            .unwrap()
            .push((complexity.to_owned(), holds.to_vec()));
        if !self.sprint_sufficient.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let id = format!("xr_sprint_{complexity}_ok");
        Ok(Some(json!({
            "route_id": id, "parameters": {"thought_level":"high"},
            "resolution": {"source":"sprint","selection":{"engine":"codex-acp",
                "model":id,"effort":"high","sufficient":true}},
        })))
    }

    fn pinned_route(
        &self,
        root: &Path,
        pin: &Value,
        _effort: Option<&str>,
    ) -> CoreResult<SessionRoute> {
        let id = pin["route_id"].as_str().unwrap_or("xr_manual");
        if self.unresolvable.lock().unwrap().iter().any(|u| u == id) {
            return Err(CoreError::Refused("native_task_route_unavailable"));
        }
        let mut route = session(root, id);
        if let Some(profile) = crate::native_routes::profile_scope::current()["id"].as_str() {
            route.connection = profile.to_owned();
        }
        Ok(route)
    }

    fn coordinator_escalation(&self, _root: &Path, ask: &Value) -> CoreResult<Value> {
        self.asks.lock().unwrap().push(ask.clone());
        // The owner edits the task while the decision is being made.
        if let Some(settings) = self.during.lock().unwrap().take() {
            let executor = self.executor.lock().unwrap().clone().expect("executor");
            let receipt = executor
                .write(move |db| {
                    cortex_core::lifecycle::event_tx(db, TASK, "NATIVE_TASK_SETTINGS", settings)?;
                    Ok(())
                })
                .unwrap();
            std::thread::spawn(move || receipt.blocking_recv())
                .join()
                .unwrap()
                .unwrap()
                .unwrap();
        }
        // A provider hold lands after the holds were read for this decision.
        let hold = self.hold_during.lock().unwrap().take();
        let reply = {
            let mut queued = self.queued.lock().unwrap();
            if queued.is_empty() {
                self.decision.lock().unwrap().clone()
            } else {
                queued.remove(0)
            }
        };
        if let Some((hold, next)) = hold {
            let executor = self.executor.lock().unwrap().clone().expect("executor");
            let receipt = executor
                .write(move |db| {
                    cortex_core::lifecycle::event_tx(db, TASK, "ROUTE_UNAVAILABLE", hold)?;
                    Ok(())
                })
                .unwrap();
            std::thread::spawn(move || receipt.blocking_recv())
                .join()
                .unwrap()
                .unwrap()
                .unwrap();
            *self.decision.lock().unwrap() = next;
        }
        Ok(reply)
    }
}

struct Fixture {
    root: PathBuf,
    runtime: Arc<Runtime>,
    routes: Arc<Scripted>,
}

async fn fixture(default_route: bool, with_task: bool) -> Fixture {
    let root = std::env::temp_dir().join(format!("auto-journey-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let routes = Arc::new(Scripted::new(default_route));
    let (path, opener) = (root.clone(), routes.clone());
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || Runtime::open(&path, "project", opener))
            .await
            .unwrap()
            .unwrap(),
    );
    *routes.executor.lock().unwrap() = Some(runtime.host.executor.clone());
    if with_task {
        runtime
            .host
            .executor
            .publication(|store| {
                cortex_core::lifecycle::TaskMachine::new(store).create(
                    TASK,
                    "Investigate the slow client rendering",
                    "owner",
                )
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }
    Fixture {
        root,
        runtime,
        routes,
    }
}

impl Fixture {
    async fn close(self) {
        self.runtime.shutdown().await;
        drop(self.runtime);
        std::fs::remove_dir_all(self.root).unwrap();
    }

    async fn event(&self, kind: &'static str, payload: Value) -> i64 {
        self.runtime
            .host
            .executor
            .write(move |db| {
                cortex_core::lifecycle::event_tx(db, TASK, kind, payload)?;
                Ok(db.query_row(
                    "SELECT max(id) FROM runtime_events WHERE task_id=?1",
                    [TASK],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap()
    }

    /// The owner saves the task's settings.
    async fn settings(&self, mode: &str, strategy: &str, adaptive: bool) -> i64 {
        self.event(
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"model":"xr_manual","effort":"","mode":"development",
                "language":"en",
                "coordinator":{"mode":mode,"strategy":strategy,"adaptiveEscalation":adaptive}},
                "activation":"next_use"}),
        )
        .await
    }

    async fn events(&self, kind: &'static str) -> Vec<Value> {
        self.runtime
            .host
            .executor
            .read(move |db| {
                let mut stmt = db
                    .prepare("SELECT payload_json FROM runtime_events WHERE type=?1 ORDER BY id")?;
                let rows = stmt.query_map([kind], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(serde_json::from_str::<Value>(&row?)?);
                }
                Ok(out)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap()
    }

    async fn state(&self) -> crate::native_route_request::State {
        self.runtime
            .host
            .executor
            .read(|db| crate::native_route_request::state(db, TASK))
            .unwrap()
            .await
            .unwrap()
            .unwrap()
    }

    /// The model the next coordinator session of the task opens on.
    async fn model(&self) -> String {
        self.runtime
            .coordinator_route(TASK, None)
            .await
            .unwrap()
            .model
    }

    async fn checkpoint(&self) -> Option<String> {
        self.runtime.route_checkpoint(TASK).await
    }

    /// An Auto task with a resolved route (the first resolution is number 1 of
    /// the strategy); returns the model it runs on.
    async fn resolved(&self, strategy: &str, adaptive: bool) -> String {
        self.settings("auto", strategy, adaptive).await;
        assert!(self.checkpoint().await.is_some());
        self.model().await
    }

    /// An accepted coordinator request, as the tool records it, bound to the
    /// resolution the task runs on now.
    async fn request(&self) -> i64 {
        let bound = self.state().await.resolution_id;
        self.event(
            "COORDINATOR_ROUTE_REQUESTED",
            json!({"requested_by":"coordinator","kind":"effort","target":"effort",
                "target_tier":null,"reason":"Wider than described.","request_key":"k1",
                "evidence":[],"unresolved_evidence":[],"args":{},"resolution_event":bound,
                "pin":{"route_id":"xr_escalated"},"reply":{"decision":"accepted"}}),
        )
        .await
    }
}

fn accepted() -> Value {
    json!({"accepted":true,"kind":"effort",
        "pin":{"route_id":"xr_escalated","parameters":{"thought_level":"xhigh"},
            "resolution":{"source":"escalation","strategy":"balanced",
                "adaptive_escalation":true,
                "classification":Classification::fallback("classifier_unavailable").to_json(),
                "difficulty":{"tier":"deep","required_capability":5},
                "selection":{"engine":"codex-acp","model":"xr_escalated","effort":"xhigh",
                    "required":5}}},
        "from":{"model":"xr_balanced_1","effort":"high"},
        "to":{"model":"xr_escalated","effort":"xhigh"},
        "capability":{"from":4,"to":5}})
}

fn codes(refusals: &[Value]) -> Vec<String> {
    refusals
        .iter()
        .map(|r| r["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A manual task running on its own route enters Auto: it gets a resolution of
/// its own (never the pin from before its manual period) and, while no
/// escalation has happened, a strategy edit chooses its first route again.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_manual_task_that_enters_auto_is_resolved_afresh_and_follows_its_strategy() {
    let fx = fixture(true, true).await;
    // An Auto period with its own pin, then a manual period.
    fx.settings("auto", "balanced", true).await;
    fx.event(
        "NATIVE_COORDINATOR_ROUTE",
        json!({"route_id":"xr_old","parameters":{},
            "resolution":{"source":"auto","strategy":"balanced","adaptive_escalation":true,
                "classification":Classification::fallback("classifier_unavailable").to_json(),
                "selection":{"engine":"codex-acp","model":"xr_old","effort":"high"}}}),
    )
    .await;
    fx.settings("manual", "balanced", true).await;
    assert_eq!(fx.model().await, "xr_manual");
    assert_eq!(
        fx.checkpoint().await,
        None,
        "a manual task is never resolved"
    );
    assert!(fx.events("NATIVE_COORDINATOR_ROUTE").await.len() == 1);

    // Back to Auto: the pre-manual pin is not reused.
    fx.settings("auto", "balanced", true).await;
    let state = fx.state().await;
    assert!(state.needs_resolution(), "the old pin must not count");
    let note = fx.checkpoint().await.expect("a fresh resolution");
    assert!(note.contains("xr_balanced_"), "{note}");
    assert_eq!(fx.model().await, "xr_balanced_1");
    assert_eq!(fx.events("NATIVE_COORDINATOR_ROUTE").await.len(), 2);

    // A strategy edit chooses the first route again under the new strategy.
    fx.settings("auto", "quality", true).await;
    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_quality_2");
    let resolution = fx.state().await.resolution;
    assert_eq!(resolution["strategy"], "quality");

    // Nothing is due now: no event, no change.
    assert_eq!(fx.checkpoint().await, None);
    assert_eq!(fx.model().await, "xr_quality_2");
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert!(fx.events("COORDINATOR_ROUTE_REFUSED").await.is_empty());
    fx.close().await;
}

/// The owner edits the task while the bounded classification runs: the result is
/// not committed over the edit, and the checkpoint resolves under the new settings.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_edit_during_classification_wins_over_the_classification_result() {
    use super::auto_route::AutoSettings;
    let fx = fixture(true, true).await;
    fx.settings("auto", "balanced", true).await;
    let provisional = fx
        .routes
        .auto_coordinator_pin(
            &fx.root,
            &Classification::fallback("classifier_unavailable").to_json(),
            "balanced",
            true,
            "auto_provisional",
        )
        .unwrap()
        .unwrap();
    fx.event("NATIVE_COORDINATOR_ROUTE", provisional).await;
    let balanced = AutoSettings {
        strategy: "balanced",
        adaptive: true,
    };
    let classification = Classification::fallback("classifier_timeout");

    // The classification starts under this generation; the owner edits meanwhile.
    let generation = fx.runtime.settings_generation(TASK).await.unwrap();
    fx.settings("auto", "quality", true).await;
    let late = fx
        .runtime
        .pin_auto_route(TASK, &balanced, &classification, generation)
        .await;
    assert!(
        late.is_none(),
        "a stale classification must not pin a route"
    );
    assert_eq!(fx.events("NATIVE_COORDINATOR_ROUTE").await.len(), 1);

    // The checkpoint resolves under the owner's edit.
    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_quality_2");
    assert_eq!(fx.state().await.resolution["strategy"], "quality");

    // Without an edit in between the result is committed.
    let generation = fx.runtime.settings_generation(TASK).await.unwrap();
    let quality = AutoSettings {
        strategy: "quality",
        adaptive: true,
    };
    let route = fx
        .runtime
        .pin_auto_route(TASK, &quality, &classification, generation)
        .await
        .expect("an unchanged generation commits");
    assert_eq!(route.model, "xr_quality_3");
    assert_eq!(fx.model().await, "xr_quality_3");
    fx.close().await;
}

/// An accepted request is applied on the state it was decided on, and the route
/// the next session opens on is the recorded pin.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_request_is_applied_at_the_checkpoint_on_the_state_it_was_decided_on() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    let request = fx.request().await;
    *fx.routes.decision.lock().unwrap() = accepted();

    let note = fx.checkpoint().await.expect("the request is applied");
    assert!(note.contains("xr_escalated"), "{note}");
    let asks = fx.routes.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["strategy"], "balanced");
    assert_eq!(asks[0]["adaptive"], true);
    assert_eq!(asks[0]["route_id"], "xr_balanced_1");
    assert_eq!(asks[0]["requested_by"], "coordinator");
    assert!(asks[0]["holds"].is_array());
    let moved = fx.events("NATIVE_COORDINATOR_ESCALATED").await;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0]["auto"], true);
    assert_eq!(moved[0]["request_event"], request);
    assert_eq!(moved[0]["pin"]["route_id"], "xr_escalated");
    assert_eq!(fx.model().await, "xr_escalated");

    // The request is closed: the next checkpoint changes nothing (it only asks
    // whether the running route is still available, and it is).
    *fx.routes.decision.lock().unwrap() = json!({"accepted":false,"code":"route_available"});
    assert_eq!(fx.checkpoint().await, None);
    assert_eq!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.len(), 1);
    assert_eq!(
        fx.routes.asks.lock().unwrap().len(),
        2,
        "only availability asked"
    );
    fx.close().await;
}

/// The owner turns escalation off after the request was accepted: the request
/// never raises the paid route, whatever the older decision said.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_request_does_not_apply_after_the_owner_disables_escalation() {
    let fx = fixture(true, true).await;
    fx.resolved("balanced", true).await;
    fx.request().await;
    *fx.routes.decision.lock().unwrap() = accepted();
    fx.settings("auto", "balanced", false).await;

    // The first checkpoint chooses the first route again under the new setting.
    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_balanced_2");
    // The second closes the request.
    assert_eq!(fx.checkpoint().await, None);
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["escalation_disabled"]
    );
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(fx.model().await, "xr_balanced_2");
    assert!(
        fx.routes.asks.lock().unwrap().is_empty(),
        "nothing was decided"
    );
    *fx.routes.decision.lock().unwrap() = json!({"accepted":false,"code":"route_available"});
    assert_eq!(fx.checkpoint().await, None);
    assert_eq!(fx.model().await, "xr_balanced_2");
    fx.close().await;
}

fn hold(connection: &str) -> Value {
    json!({"connection_id":connection,"engine":"codex-acp","observed_model":"xr_escalated",
        "reason":"engine_authentication_required","observed_at_ms":0,
        "expires_at":"2999-01-01T00:00:00+00:00"})
}

/// An availability hold recorded after the decision read the holds and before it
/// is written: the stale decision (which would pin the route the hold now blocks)
/// is not recorded, and the checkpoint decides again on the holds the store has.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_recorded_while_a_request_is_decided_is_not_pinned_over() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.request().await;
    *fx.routes.decision.lock().unwrap() = accepted();
    // The first decision is accepted; the hold lands during it, and the decision
    // made again on the new holds finds no sufficient route.
    *fx.routes.hold_during.lock().unwrap() = Some((
        hold("fixture"),
        json!({"accepted":false,"code":"no_sufficient_route"}),
    ));

    assert_eq!(
        fx.checkpoint().await,
        None,
        "the stale decision is never applied"
    );
    let asks = fx.routes.asks.lock().unwrap().clone();
    // The request decided on no holds, the request decided again on the hold, and
    // the availability look that follows the closed request.
    assert_eq!(
        asks.len(),
        3,
        "decided again after the hold arrived: {asks:?}"
    );
    assert_eq!(asks[0]["holds"], json!([]));
    for ask in &asks[1..] {
        assert_eq!(ask["holds"].as_array().map(Vec::len), Some(1));
        assert_eq!(ask["holds"][0]["connection_id"], "fixture");
    }
    assert!(
        fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty(),
        "no pin was recorded on the evidence the hold outdated"
    );
    assert_eq!(fx.model().await, "xr_balanced_1");
    // The decision on the new evidence is what is recorded.
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["no_sufficient_route"]
    );
    fx.close().await;
}

/// A hold that is already retained when the decision reads it is part of the
/// decision, so the decision is recorded as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_the_decision_already_saw_does_not_block_its_record() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.event("ROUTE_UNAVAILABLE", hold("other")).await;
    fx.request().await;
    *fx.routes.decision.lock().unwrap() = accepted();

    assert!(fx.checkpoint().await.is_some());
    let asks = fx.routes.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["holds"].as_array().map(Vec::len), Some(1));
    assert_eq!(fx.model().await, "xr_escalated");
    fx.close().await;
}

/// A strategy edit after the request moves the first route; the request was
/// decided on the earlier resolution, so it is closed instead of applied.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_request_is_closed_when_a_strategy_edit_moved_the_resolution() {
    let fx = fixture(true, true).await;
    fx.resolved("balanced", true).await;
    fx.request().await;
    fx.settings("auto", "quality", true).await;

    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_quality_2");
    assert_eq!(fx.checkpoint().await, None);
    assert!(
        fx.routes.asks.lock().unwrap().len() <= 1,
        "only availability may ask"
    );
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["state_changed"]
    );
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(fx.model().await, "xr_quality_2");
    fx.close().await;
}

/// The owner edits the settings while the checkpoint is deciding the request:
/// the older decision is not recorded, and the recorded route and the route the
/// next session opens on agree.
#[tokio::test(flavor = "multi_thread")]
async fn a_settings_change_while_a_request_is_decided_wins_over_the_decision() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.request().await;
    *fx.routes.decision.lock().unwrap() = accepted();
    *fx.routes.during.lock().unwrap() = Some(
        json!({"settings":{"model":"xr_manual","effort":"","mode":"development","language":"en",
            "coordinator":{"mode":"auto","strategy":"balanced","adaptiveEscalation":false}},
            "activation":"next_use"}),
    );

    assert_eq!(fx.checkpoint().await, None, "the stale decision is dropped");
    assert_eq!(fx.routes.asks.lock().unwrap().len(), 1);
    *fx.routes.decision.lock().unwrap() = json!({"accepted":false,"code":"route_available"});
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert!(fx.events("COORDINATOR_ROUTE_REFUSED").await.is_empty());
    assert_eq!(fx.model().await, "xr_balanced_1");

    // The next checkpoints settle on the owner's edit.
    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_balanced_2");
    assert_eq!(fx.checkpoint().await, None);
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["escalation_disabled"]
    );
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(fx.model().await, "xr_balanced_2");
    assert_eq!(
        fx.routes.asks.lock().unwrap().len(),
        1,
        "never decided again"
    );
    fx.close().await;
}

/// An accepted fallback of the availability look that follows a closed request.
fn fallback() -> Value {
    json!({"accepted":true,"kind":"availability",
        "pin":{"route_id":"xr_fallback","parameters":{"thought_level":"high"},
            "resolution":{"source":"availability","strategy":"balanced",
                "adaptive_escalation":true,
                "classification":Classification::fallback("classifier_unavailable").to_json(),
                "difficulty":{"tier":"standard","composite":2.0,"required_capability":4},
                "selection":{"engine":"codex-acp","model":"xr_fallback","effort":"high",
                    "required":4}}},
        "from":{"model":"xr_balanced_1","effort":"high"},
        "to":{"model":"xr_fallback","effort":"high"},
        "capability":{"from":0,"to":4}})
}

/// An accepted request is refused at the checkpoint because the running account
/// has since been exhausted. Closing the request moves the task state, so the
/// availability fallback is decided on the state the refusal produced: it is
/// recorded as the route pin of this very checkpoint and the next session loads it.
#[tokio::test(flavor = "multi_thread")]
async fn an_availability_fallback_after_a_refused_request_is_pinned_at_the_same_checkpoint() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.request().await;
    *fx.routes.queued.lock().unwrap() = vec![
        json!({"accepted":false,"code":"quota_exhausted_for_target"}),
        fallback(),
    ];

    let note = fx
        .checkpoint()
        .await
        .expect("the fallback is applied at the same checkpoint");
    assert!(note.contains("xr_fallback"), "{note}");
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["quota_exhausted_for_target"]
    );
    let moved = fx.events("NATIVE_COORDINATOR_ESCALATED").await;
    assert_eq!(moved.len(), 1, "the fallback pin was recorded");
    assert_eq!(moved[0]["kind"], "availability");
    assert_eq!(moved[0]["pin"]["route_id"], "xr_fallback");
    // The route the same turn loads is the fallback, not the exhausted route.
    assert_eq!(fx.model().await, "xr_fallback");
    let asks = fx.routes.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[0]["kind"], "effort");
    assert_eq!(asks[1]["kind"], "availability");
    assert!(fx.state().await.pending.is_none(), "the request is closed");
    fx.close().await;
}

/// A strategy edit chooses the first route again on the retained availability
/// holds: a route a hold applies to loses to a viable replacement.
#[tokio::test(flavor = "multi_thread")]
async fn a_strategy_edit_reselects_on_the_retained_holds() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.event("ROUTE_UNAVAILABLE", hold("fixture")).await;
    fx.settings("auto", "quality", true).await;

    assert!(fx.checkpoint().await.is_some());
    assert_eq!(fx.model().await, "xr_quality_2_viable");
    let seen = fx.routes.pin_holds.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].is_empty(), "the first resolution had no holds");
    assert_eq!(seen[1].len(), 1);
    assert_eq!(seen[1][0]["connection_id"], "fixture");
    fx.close().await;
}

/// A hold recorded while the reselection is decided outdates it: the pin that
/// rested on the older evidence is not recorded, and the checkpoint decides again.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_recorded_while_a_strategy_edit_is_resolved_is_decided_again() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.settings("auto", "quality", true).await;
    *fx.routes.hold_during_pin.lock().unwrap() = Some(hold("fixture"));

    assert!(fx.checkpoint().await.is_some());
    let seen = fx.routes.pin_holds.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        3,
        "decided again once the hold had landed: {seen:?}"
    );
    assert!(seen[1].is_empty());
    assert_eq!(seen[2].len(), 1);
    assert_eq!(fx.model().await, "xr_quality_3_viable");
    assert_eq!(
        fx.events("NATIVE_COORDINATOR_ROUTE").await.len(),
        2,
        "the pin decided before the hold was never recorded"
    );
    fx.close().await;
}

/// The first resolution after the classification rests on the retained holds like
/// every later decision: a held route loses to a viable replacement, and a hold
/// recorded while it is decided makes it be decided again before anything is pinned.
#[tokio::test(flavor = "multi_thread")]
async fn the_classified_first_route_is_decided_on_the_retained_holds() {
    use super::auto_route::AutoSettings;
    let balanced = AutoSettings {
        strategy: "balanced",
        adaptive: true,
    };
    let classification = Classification::fallback("classifier_timeout");

    let fx = fixture(true, true).await;
    fx.settings("auto", "balanced", true).await;
    fx.event("ROUTE_UNAVAILABLE", hold("fixture")).await;
    let generation = fx.runtime.settings_generation(TASK).await.unwrap();
    let route = fx
        .runtime
        .pin_auto_route(TASK, &balanced, &classification, generation)
        .await
        .expect("a viable route exists");
    assert_eq!(route.model, "xr_balanced_1_viable");
    let seen = fx.routes.pin_holds.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0][0]["connection_id"], "fixture");
    fx.close().await;

    // A hold lands while the first route is being decided.
    let fx = fixture(true, true).await;
    fx.settings("auto", "balanced", true).await;
    *fx.routes.hold_during_pin.lock().unwrap() = Some(hold("fixture"));
    let generation = fx.runtime.settings_generation(TASK).await.unwrap();
    let route = fx
        .runtime
        .pin_auto_route(TASK, &balanced, &classification, generation)
        .await
        .expect("decided again on the new hold");
    assert_eq!(route.model, "xr_balanced_2_viable");
    let seen = fx.routes.pin_holds.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].is_empty());
    assert_eq!(seen[1].len(), 1);
    assert_eq!(
        fx.events("NATIVE_COORDINATOR_ROUTE").await.len(),
        1,
        "the pin decided before the hold was never recorded"
    );
    fx.close().await;
}

/// Start resolves Auto before it consults the manual default: a stale or
/// unavailable default route does not refuse a task whose Auto pool has a route.
#[tokio::test(flavor = "multi_thread")]
async fn start_resolves_auto_before_the_unavailable_manual_default() {
    let fx = fixture(false, false).await;
    let request = |id: &str, operation: &str, target: Value, version: Value, payload: Value| {
        json!({"protocol":{"major":1,"minor":8},"requestId":id,"projectId":"project",
            "actorId":crate::actor(),"operation":operation,"target":target,
            "expectedVersion":version,"ownerEpoch":null,"payload":payload})
    };
    let draft = fx
        .runtime
        .command(
            "project".into(),
            request(
                "draft",
                "tasks.create",
                json!("project"),
                json!("0"),
                json!({"description":"Investigate the slow client rendering",
                    "checkout":{"kind":"main"},
                    "settings":{"model":"xr_manual","effort":"","mode":"development",
                        "language":"en",
                        "coordinator":{"mode":"auto","strategy":"balanced",
                            "adaptiveEscalation":true}}}),
            ),
        )
        .await
        .unwrap();
    fx.runtime
        .command(
            "project".into(),
            request(
                "start",
                "tasks.start",
                draft["target"].clone(),
                draft["entityVersion"].clone(),
                json!({}),
            ),
        )
        .await
        .expect("Auto has a route, so Start is not refused for the manual default");

    // The provisional pin at Start, then the classified one before the first turn.
    let mut pins = Vec::new();
    for _ in 0..300 {
        pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
        if pins.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pins.len() >= 2, "{pins:?}");
    assert_eq!(pins[0]["resolution"]["source"], "auto_provisional");
    assert_eq!(pins[1]["resolution"]["source"], "auto_fallback");
    assert_eq!(pins[1]["route_id"], "xr_balanced_1");
    fx.close().await;
}

/// Start refuses when the Auto pool is held/unavailable even if the saved manual
/// route can be launched. The neighboring `start_resolves_auto_before_the_unavailable_manual_default`
/// test covers the viable-Auto control.
#[tokio::test(flavor = "multi_thread")]
async fn start_refuses_auto_when_only_manual_route_is_usable() {
    let fx = fixture(true, false).await;
    let request = |id: &str, operation: &str, target: Value, version: Value, payload: Value| {
        json!({"protocol":{"major":1,"minor":8},"requestId":id,"projectId":"project",
            "actorId":crate::actor(),"operation":operation,"target":target,
            "expectedVersion":version,"ownerEpoch":null,"payload":payload})
    };
    let draft = fx
        .runtime
        .command(
            "project".into(),
            request(
                "draft",
                "tasks.create",
                json!("project"),
                json!("0"),
                json!({"description":"Investigate rendering","checkout":{"kind":"main"},
            "settings":{"model":"xr_manual","effort":"","mode":"development",
                "language":"en","coordinator":{"mode":"auto","strategy":"balanced",
                    "adaptiveEscalation":true}}}),
            ),
        )
        .await
        .unwrap();
    fx.routes
        .auto_route_unavailable
        .store(true, Ordering::SeqCst);
    let result = fx
        .runtime
        .command(
            "project".into(),
            request(
                "start",
                "tasks.start",
                draft["target"].clone(),
                draft["entityVersion"].clone(),
                json!({}),
            ),
        )
        .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("auto_route_unavailable"));
    assert!(fx.events("NATIVE_TASK_STARTED").await.is_empty());
    fx.close().await;
}

/// An authentication refusal of an Auto coordinator before work moves the task
/// through the shared availability decision: the failed route is ruled out as a
/// hold on its connection, the decision keeps the recorded requirement, and the
/// pin is recorded as an Auto availability move. With no adequate route nothing
/// is substituted. A manual task keeps its own alternate (here: none) and never asks.
#[tokio::test(flavor = "multi_thread")]
async fn an_authentication_retry_of_an_auto_coordinator_uses_the_availability_decision() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    let failed = session(&fx.root, "xr_balanced_1");
    *fx.routes.decision.lock().unwrap() = fallback();
    let alternate = fx
        .runtime
        .escalate_coordinator(TASK, &failed, "authentication")
        .await
        .unwrap()
        .expect("the decision pinned a replacement");
    assert_eq!(alternate.model, "xr_fallback");
    let asks = fx.routes.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["kind"], "availability");
    let holds = asks[0]["holds"].as_array().unwrap();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!(holds[0]["connection_id"], "fixture");
    assert_eq!(holds[0]["reason"], "engine_authentication_required");
    assert!(
        holds[0]["model"].is_null(),
        "the account, not one model, is ruled out"
    );
    let moved = fx.events("NATIVE_COORDINATOR_ESCALATED").await;
    assert_eq!(moved.len(), 1);
    assert_eq!(
        (moved[0]["auto"].clone(), moved[0]["kind"].clone()),
        (json!(true), json!("availability"))
    );
    assert_eq!(fx.model().await, "xr_fallback");
    assert!(
        fx.events("ROUTE_UNAVAILABLE").await.is_empty(),
        "the hold is local to the decision"
    );
    fx.close().await;

    // No allowed route keeps the requirement: no substitute, the gap is recorded.
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    *fx.routes.decision.lock().unwrap() = json!({"accepted":false,"code":"no_adequate_fallback"});
    let none = fx
        .runtime
        .escalate_coordinator(TASK, &session(&fx.root, "xr_balanced_1"), "authentication")
        .await
        .unwrap();
    assert!(none.is_none());
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(
        codes(&fx.events("COORDINATOR_ROUTE_REFUSED").await),
        ["no_adequate_fallback"]
    );
    assert_eq!(fx.model().await, "xr_balanced_1");
    fx.close().await;

    // A manual task never asks the Auto decision.
    let fx = fixture(true, true).await;
    fx.settings("manual", "balanced", true).await;
    let none = fx
        .runtime
        .escalate_coordinator(TASK, &session(&fx.root, "xr_manual"), "authentication")
        .await
        .unwrap();
    assert!(none.is_none());
    assert!(fx.routes.asks.lock().unwrap().is_empty());
    fx.close().await;
}

/// A stale Auto pin (its route left the allowed pool) never falls through to the
/// manual settings route: the shared availability decision picks the route, and
/// with none adequate the task stops with an explicit reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_unresolvable_auto_pin_recovers_through_the_decision_not_the_manual_route() {
    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.routes
        .unresolvable
        .lock()
        .unwrap()
        .push("xr_balanced_1".into());
    *fx.routes.decision.lock().unwrap() = fallback();
    assert_eq!(fx.model().await, "xr_fallback", "not the manual route");
    let asks = fx.routes.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["kind"], "availability");
    assert_eq!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.len(), 1);
    fx.close().await;

    let fx = fixture(true, true).await;
    assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
    fx.routes
        .unresolvable
        .lock()
        .unwrap()
        .push("xr_balanced_1".into());
    *fx.routes.decision.lock().unwrap() = json!({"accepted":false,"code":"no_adequate_fallback"});
    let error = fx
        .runtime
        .coordinator_route(TASK, None)
        .await
        .err()
        .expect("no adequate route stops the task");
    assert_eq!(error.code(), "auto_route_unavailable");
    fx.close().await;

    // A manual task whose stored route is gone keeps the manual fallbacks.
    let fx = fixture(true, true).await;
    fx.settings("manual", "balanced", true).await;
    assert_eq!(fx.model().await, "xr_manual");
    assert!(fx.routes.asks.lock().unwrap().is_empty());
    fx.close().await;
}

/// The provisional pin at Start is recorded only against the holds it was decided
/// on: a hold that lands between that decision and its write leaves the task
/// unpinned, and the classified pin that follows is decided on the new hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_landing_before_the_provisional_pin_is_written_leaves_it_unrecorded() {
    let fx = fixture(false, true).await;
    *fx.routes.hold_during_pin.lock().unwrap() = Some(hold("fixture"));
    let request = |id: &str, operation: &str, target: Value, version: Value, payload: Value| {
        json!({"protocol":{"major":1,"minor":8},"requestId":id,"projectId":"project",
            "actorId":crate::actor(),"operation":operation,"target":target,
            "expectedVersion":version,"ownerEpoch":null,"payload":payload})
    };
    let draft = fx
        .runtime
        .command(
            "project".into(),
            request(
                "draft",
                "tasks.create",
                json!("project"),
                json!("0"),
                json!({"description":"Investigate the slow client rendering",
                    "checkout":{"kind":"main"},
                    "settings":{"model":"xr_manual","effort":"","mode":"development",
                        "language":"en",
                        "coordinator":{"mode":"auto","strategy":"balanced",
                            "adaptiveEscalation":true}}}),
            ),
        )
        .await
        .unwrap();
    fx.runtime
        .command(
            "project".into(),
            request(
                "start",
                "tasks.start",
                draft["target"].clone(),
                draft["entityVersion"].clone(),
                json!({}),
            ),
        )
        .await
        .unwrap();
    for _ in 0..300 {
        if !fx.events("NATIVE_COORDINATOR_ROUTE").await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give a (wrongly) recorded provisional pin the time to show up.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
    assert_eq!(
        pins.len(),
        1,
        "only the classified pin is recorded: {pins:?}"
    );
    assert_eq!(pins[0]["resolution"]["source"], "auto_fallback");
    assert_eq!(
        pins[0]["route_id"], "xr_balanced_1_viable",
        "decided on the new hold"
    );
    fx.close().await;
}

/// An Auto task with no resolved route of its own (every Auto candidate is held,
/// unavailable or insufficient) never runs on its saved manual route, even when
/// that route is usable: the turn stops with `auto_route_unavailable`, and the
/// route is decided again on the holds found when they clear.
#[tokio::test(flavor = "multi_thread")]
async fn an_auto_task_without_a_route_never_runs_on_its_manual_route() {
    let fx = fixture(true, true).await;
    fx.settings("auto", "balanced", true).await;
    fx.routes
        .auto_route_unavailable
        .store(true, Ordering::SeqCst);
    let error = fx
        .runtime
        .coordinator_route(TASK, None)
        .await
        .err()
        .expect("no Auto route: the manual route is not substituted");
    assert_eq!(error.code(), "auto_route_unavailable");
    assert!(fx.events("NATIVE_COORDINATOR_ROUTE").await.is_empty());
    // The reason is a typed route block: the task pauses on it and retries.
    assert!(cortex_core::lifecycle::automatic::route_blocked(
        error.code()
    ));

    // The holds clear: the same call resolves an Auto route (the viable control).
    fx.routes
        .auto_route_unavailable
        .store(false, Ordering::SeqCst);
    let route = fx.runtime.coordinator_route(TASK, None).await.unwrap();
    assert_ne!(route.model, "xr_manual");
    assert!(route.model.starts_with("xr_balanced_"), "{}", route.model);
    assert_eq!(fx.events("NATIVE_COORDINATOR_ROUTE").await.len(), 1);
    fx.close().await;
}

/// The settings of an automatic sprint member: a route the runtime chose from
/// the declared complexity, or an explicit owner choice (no `sprintRoute`).
async fn member(fx: &Fixture, automatic: bool) {
    let mut settings =
        json!({"model":"xr_manual","effort":"","mode":"development","language":"en"});
    if automatic {
        settings["sprintRoute"] = json!({"origin":"automatic","complexity":"high"});
    }
    fx.event(
        "NATIVE_TASK_SETTINGS",
        json!({"settings":settings,"activation":"initial"}),
    )
    .await;
}

/// A held route of an automatic sprint member is replaced, at dispatch, by the
/// route the shared policy picks for the member's declared complexity on the
/// current holds (a sufficient one), never by the unpriced legacy alternate.
/// The route actually loaded afterwards is that route.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_automatic_sprint_member_moves_to_a_sufficient_route_at_dispatch() {
    let fx = fixture(true, true).await;
    member(&fx, true).await;
    assert_eq!(fx.state().await.sprint.as_deref(), Some("high"));
    assert_eq!(fx.model().await, "xr_manual");
    // Nothing is held: nothing moves.
    assert_eq!(fx.checkpoint().await, None);
    assert!(fx.routes.sprint_calls.lock().unwrap().is_empty());

    fx.routes
        .held_models
        .lock()
        .unwrap()
        .push("xr_manual".into());
    let note = fx.checkpoint().await.expect("the held route is replaced");
    assert!(note.contains("xr_sprint_high_ok"), "{note}");
    let calls = fx.routes.sprint_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0, "high",
        "the declared complexity is the requirement"
    );
    // The route actually loaded for the next coordinator session.
    assert_eq!(fx.model().await, "xr_sprint_high_ok");
    let moved = fx.events("NATIVE_COORDINATOR_ESCALATED").await;
    assert_eq!(moved.len(), 1);
    assert_eq!(
        (moved[0]["auto"].clone(), moved[0]["kind"].clone()),
        (json!(true), json!("availability"))
    );
    // No manual alternate and no Auto escalation decision was consulted.
    assert!(fx.routes.asks.lock().unwrap().is_empty());
    // The moved route is current: the next checkpoint finds nothing to do.
    assert_eq!(fx.checkpoint().await, None);
    fx.close().await;

    // Recovery after the route failed (its health refused at the turn): the failed
    // route is ruled out and the declared requirement still decides.
    let fx = fixture(true, true).await;
    member(&fx, true).await;
    let current = session(&fx.root, "xr_manual");
    let alternate = fx
        .runtime
        .escalate_coordinator(TASK, &current, "route_unavailable")
        .await
        .unwrap()
        .expect("a sufficient route exists");
    assert_eq!(alternate.model, "xr_sprint_high_ok");
    let calls = fx.routes.sprint_calls.lock().unwrap().clone();
    assert_eq!(
        calls[0].1.len(),
        1,
        "the failed route joined the holds: {calls:?}"
    );
    assert_eq!(fx.model().await, "xr_sprint_high_ok");
    fx.close().await;
}

/// With no route that covers the declared complexity the member keeps its held
/// route (the turn refuses it with a typed reason): it never takes a weaker one.
/// An explicit sprint choice (no `sprintRoute`) is never decided by the policy.
#[tokio::test(flavor = "multi_thread")]
async fn an_automatic_sprint_member_never_takes_an_insufficient_route() {
    let fx = fixture(true, true).await;
    member(&fx, true).await;
    fx.routes.sprint_sufficient.store(false, Ordering::SeqCst);
    fx.routes
        .held_models
        .lock()
        .unwrap()
        .push("xr_manual".into());
    assert_eq!(fx.checkpoint().await, None);
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(fx.model().await, "xr_manual");
    let current = session(&fx.root, "xr_manual");
    assert!(fx
        .runtime
        .escalate_coordinator(TASK, &current, "route_unavailable")
        .await
        .unwrap()
        .is_none());
    fx.close().await;

    // An explicit sprint choice keeps its manual behavior: no sprint decision.
    let fx = fixture(true, true).await;
    member(&fx, false).await;
    assert_eq!(fx.state().await.sprint, None);
    fx.routes
        .held_models
        .lock()
        .unwrap()
        .push("xr_manual".into());
    assert_eq!(fx.checkpoint().await, None);
    assert!(fx.routes.sprint_calls.lock().unwrap().is_empty());
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    fx.close().await;
}

fn request(id: &str, operation: &str, target: Value, version: Value, payload: Value) -> Value {
    json!({"protocol":{"major":1,"minor":8},"requestId":id,"projectId":"project",
        "actorId":crate::actor(),"operation":operation,"target":target,
        "expectedVersion":version,"ownerEpoch":null,"payload":payload})
}

/// Create and Start an Auto draft whose saved manual model is usable; returns the
/// runtime task id.
async fn start_auto(fx: &Fixture) -> String {
    // These tests drive every route reselection themselves: a driver's end must not
    // also start a background continuation follower, which would decide the same
    // route on its own and record a pin the test did not ask for.
    fx.runtime
        .followers
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let draft = fx
        .runtime
        .command(
            "project".into(),
            request(
                "draft",
                "tasks.create",
                json!("project"),
                json!("0"),
                json!({"description":"Investigate the slow client rendering",
                    "checkout":{"kind":"main"},
                    "settings":{"model":"xr_manual","effort":"","mode":"development",
                        "language":"en",
                        "coordinator":{"mode":"auto","strategy":"balanced",
                            "adaptiveEscalation":true}}}),
            ),
        )
        .await
        .unwrap();
    fx.runtime
        .command(
            "project".into(),
            request(
                "start",
                "tasks.start",
                draft["target"].clone(),
                draft["entityVersion"].clone(),
                json!({}),
            ),
        )
        .await
        .expect("Start is accepted: Auto has a provisional route");
    for _ in 0..300 {
        if fx.events("NATIVE_COORDINATOR_ROUTE").await.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The admission job drives the first coordinator turn right after pinning, and
    // that turn decides the route too. Let it end before the test changes the
    // scripted routes or decides again itself: otherwise, under load, its decision
    // can land after the change and record a pin the test did not ask for. The pump
    // of the admitted task reports the end of that driver (a dropped sender means
    // the job is gone); a missing pump is not settled.
    let mut settled = false;
    for _ in 0..600 {
        settled = {
            let pumps = fx.runtime.pumps.lock().await;
            !pumps.is_empty()
                && pumps
                    .values()
                    .all(|pump| pump.done.has_changed().is_err() || *pump.done.borrow())
        };
        if settled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        settled,
        "the first coordinator driver did not settle within 30s before the routes change"
    );
    fx.runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT task_id FROM runtime_events WHERE type='NATIVE_START_ADMITTED' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

/// A classified route that does not cover the assessed requirement (a Deep task on
/// a weaker pool, for instance) is recorded with its classification but never runs:
/// not the strongest pair that exists, not the provisional route, not the saved
/// manual model. When a covering route appears the same assessment is decided again
/// on the current holds, without a new classification.
#[tokio::test(flavor = "multi_thread")]
async fn a_classified_route_below_the_requirement_never_runs_and_is_decided_again() {
    let fx = fixture(true, false).await;
    fx.routes
        .classified_insufficient
        .store(true, Ordering::SeqCst);
    let task = start_auto(&fx).await;
    let pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
    assert_eq!(pins[0]["resolution"]["source"], "auto_provisional");
    assert_eq!(pins[0]["resolution"]["selection"]["covers"], true);
    assert_eq!(pins[1]["resolution"]["selection"]["covers"], false);
    let error = fx
        .runtime
        .coordinator_route(&task, None)
        .await
        .err()
        .expect("the insufficient pair is not a route to run");
    assert_eq!(error.code(), "auto_route_unavailable");
    assert!(cortex_core::lifecycle::automatic::route_blocked(
        error.code()
    ));
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());
    assert_eq!(fx.events("NATIVE_COORDINATOR_ROUTE").await.len(), 2);

    // A covering route is available now: the recorded classification is decided
    // again (its source says it was not classified anew) and that route runs.
    fx.routes
        .classified_insufficient
        .store(false, Ordering::SeqCst);
    let route = fx.runtime.coordinator_route(&task, None).await.unwrap();
    assert!(route.model.starts_with("xr_balanced_"), "{}", route.model);
    assert_ne!(route.model, "xr_balanced_0", "not the provisional route");
    let pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
    assert_eq!(pins.len(), 3, "{pins:?}");
    assert_eq!(
        pins[2]["resolution"]["source"],
        pins[1]["resolution"]["source"]
    );
    assert_eq!(
        pins[2]["resolution"]["classification"],
        pins[1]["resolution"]["classification"]
    );
    fx.close().await;
}

/// A provisional estimate that does not cover its (unassessed) requirement does not
/// refuse Start, because the task may be Light; once the classification covers it
/// the classified route runs. The provisional pin itself never authorizes a run.
#[tokio::test(flavor = "multi_thread")]
async fn an_insufficient_provisional_pin_neither_refuses_start_nor_runs() {
    let fx = fixture(true, false).await;
    fx.routes
        .provisional_insufficient
        .store(true, Ordering::SeqCst);
    let task = start_auto(&fx).await;
    let pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
    assert_eq!(pins[0]["resolution"]["source"], "auto_provisional");
    assert_eq!(pins[0]["resolution"]["selection"]["covers"], false);
    assert_eq!(pins[1]["resolution"]["selection"]["covers"], true);
    assert_eq!(pins[1]["route_id"], "xr_balanced_1");
    let route = fx.runtime.coordinator_route(&task, None).await.unwrap();
    assert_eq!(route.model, "xr_balanced_1");
    fx.close().await;
}

/// A provisional route was selectable but the classified decision finds none: the
/// provisional pin loses its authority (an unresolved decision is recorded with the
/// classification) and the task stops on `auto_route_unavailable`; the viable control
/// resolves again without a manual or provisional route.
#[tokio::test(flavor = "multi_thread")]
async fn a_provisional_route_never_runs_after_the_classified_decision_finds_none() {
    let fx = fixture(true, false).await;
    fx.routes.classified_none.store(true, Ordering::SeqCst);
    let task = start_auto(&fx).await;
    let pins = fx.events("NATIVE_COORDINATOR_ROUTE").await;
    assert_eq!(pins[0]["resolution"]["source"], "auto_provisional");
    assert!(pins[1]["route_id"].is_null(), "{pins:?}");
    assert!(pins[1]["resolution"]["selection"].is_null());
    assert!(pins[1]["resolution"]["classification"].is_object());
    let error = fx
        .runtime
        .coordinator_route(&task, None)
        .await
        .err()
        .expect("stops");
    assert_eq!(error.code(), "auto_route_unavailable");

    fx.routes.classified_none.store(false, Ordering::SeqCst);
    let route = fx.runtime.coordinator_route(&task, None).await.unwrap();
    assert!(route.model.starts_with("xr_balanced_"), "{}", route.model);
    assert_ne!(route.model, "xr_manual");
    assert_ne!(route.model, "xr_balanced_0");
    fx.close().await;
}

/// An ordinary (manual) pin written under an Auto task's settings is not the
/// policy's resolution: it never runs the task, and recovery never offers the manual
/// alternate for it. (Starting rework of a closed, unexecuted Auto draft used to
/// record exactly such a pin.)
#[tokio::test(flavor = "multi_thread")]
async fn a_manual_pin_under_auto_settings_is_not_an_automatic_route() {
    let fx = fixture(true, true).await;
    fx.settings("auto", "balanced", true).await;
    fx.event(
        "NATIVE_COORDINATOR_ROUTE",
        json!({"route_id":"xr_manual","parameters":{}}),
    )
    .await;
    fx.routes
        .auto_route_unavailable
        .store(true, Ordering::SeqCst);
    let error = fx
        .runtime
        .coordinator_route(TASK, None)
        .await
        .err()
        .expect("stops");
    assert_eq!(error.code(), "auto_route_unavailable");
    let current = session(&fx.root, "xr_manual");
    assert!(fx
        .runtime
        .escalate_coordinator(TASK, &current, "native_turn_degenerate")
        .await
        .unwrap()
        .is_none());
    assert!(fx.routes.asks.lock().unwrap().is_empty());
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());

    // The viable control: the policy resolves the task itself.
    fx.routes
        .auto_route_unavailable
        .store(false, Ordering::SeqCst);
    let route = fx.runtime.coordinator_route(TASK, None).await.unwrap();
    assert!(route.model.starts_with("xr_balanced_"), "{}", route.model);
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_and_unbound_sprint_start_resolve_the_pin_in_the_task_profile() {
    let fx = fixture(true, false).await;
    for mut settings in [
        json!({"coordinator":{"mode":"auto","strategy":"balanced","adaptiveEscalation":true}}),
        json!({"sprintRoute":{"origin":"automatic","complexity":"high"}}),
    ] {
        settings["profile"] = json!({"id":"team","digest":"a".repeat(64)});
        let start = fx.runtime.start_route(Some(&settings)).await.unwrap();
        assert_eq!(start.route.connection, "team");
        assert!(crate::native_routes::profile_scope::current().is_null());
    }
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_fallback_keeps_the_profile_when_restoring_an_inherited_pin() {
    let fx = fixture(true, true).await;
    fx.event(
        "NATIVE_TASK_SETTINGS",
        json!({"settings":{"model":"","effort":"","mode":"guarded","language":"en",
            "profile":{"id":"team","digest":"a".repeat(64)}}}),
    )
    .await;
    fx.event(
        "NATIVE_COORDINATOR_ROUTE",
        json!({"route_id":"xr_old","parameters":{}}),
    )
    .await;
    fx.routes.unresolvable.lock().unwrap().push("xr_old".into());
    assert_eq!(fx.model().await, "xr_team");
    let events = fx.events("NATIVE_ROUTE_FALLBACK").await;
    assert_eq!(events[0]["from"]["model"], "xr_old");
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn task_settings_retry_uses_the_original_request_before_profile_pinning() {
    let fx = fixture(true, true).await;
    fx.runtime.host.executor.write(|db| {
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at)
            VALUES ('fixture','project','Fixture',1,'fixture-ex','now')", [])?;
        db.execute("INSERT INTO acp_host_sessions
            SELECT 'fixture-session',project_root,id,?,'{}','[]','now',NULL FROM tasks WHERE id='t'",
            [r#"{"name":"cortex-native"}"#])?;
        db.execute("INSERT INTO workspace_executions(execution_id,task_id,runtime_task_id,acp_session_id,owner_epoch,bound_at)
            SELECT 'fixture-ex','fixture','t','fixture-session',epoch,'now' FROM task_owners WHERE task_id='t'", [])?;
        cortex_core::lifecycle::event_tx(db, TASK, "NATIVE_TASK_ADOPTED", json!({"execution_host":"rust"}))?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let mut request = json!({"action":"task_settings","projectId":"project",
        "executionId":"fixture-ex","requestId":"choose-team","settings":{
            "model":"xr_manual","effort":"","mode":"guarded","language":"en",
            "profile":{"id":"team"}}});
    let submit = |request| fx.runtime.owner_control("project".into(), request);
    let first = submit(request.clone()).await.unwrap();
    assert_eq!(submit(request.clone()).await.unwrap(), first);
    let events = fx.events("NATIVE_TASK_SETTINGS").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["settings"]["profile"]["digest"], "a".repeat(64));
    request["settings"]["language"] = json!("ru");
    assert_eq!(
        submit(request).await.unwrap_err().code(),
        "payload_conflict"
    );
    fx.close().await;
}

/// The route a Start (and the rework Start of an unexecuted draft) begins on.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_route_follows_the_policy_for_auto_and_for_unbound_sprint_members() {
    let fx = fixture(true, false).await;
    let auto = json!({"model":"xr_manual","effort":"","mode":"development","language":"en",
        "coordinator":{"mode":"auto","strategy":"balanced","adaptiveEscalation":true}});
    fx.routes
        .auto_route_unavailable
        .store(true, Ordering::SeqCst);
    let refused = fx
        .runtime
        .start_route(Some(&auto))
        .await
        .err()
        .expect("refused");
    assert_eq!(refused.code(), "auto_route_unavailable");
    fx.routes
        .auto_route_unavailable
        .store(false, Ordering::SeqCst);
    let start = fx.runtime.start_route(Some(&auto)).await.unwrap();
    assert_eq!(start.route.model, "xr_balanced_0");
    assert!(start.pin.is_some() && start.decided_on.is_some());

    // A manual draft takes its saved model; no hold decided it.
    let manual = json!({"model":"xr_manual","effort":"","mode":"development","language":"en"});
    let start = fx.runtime.start_route(Some(&manual)).await.unwrap();
    assert_eq!(start.route.model, "xr_manual");
    assert!(start.decided_on.is_none());

    // An automatic sprint member with no route of its own is decided on its
    // declared complexity, never on the owner's default coordinator.
    let member = json!({"mode":"auto","language":"en",
        "sprintRoute":{"origin":"automatic","complexity":"high"}});
    fx.routes.sprint_sufficient.store(false, Ordering::SeqCst);
    let refused = fx
        .runtime
        .start_route(Some(&member))
        .await
        .err()
        .expect("refused");
    assert_eq!(refused.code(), "auto_route_unavailable");
    fx.routes.sprint_sufficient.store(true, Ordering::SeqCst);
    let start = fx.runtime.start_route(Some(&member)).await.unwrap();
    assert_eq!(start.route.model, "xr_sprint_high_ok");
    assert!(start.decided_on.is_some());
    let calls = fx.routes.sprint_calls.lock().unwrap().clone();
    assert!(calls.iter().all(|c| c.0 == "high"), "{calls:?}");
    fx.close().await;
}

/// An automatic sprint member that kept its declared complexity but got no route
/// when its tasks were created is routed at dispatch; with no covering route it
/// stops (never on the default coordinator), and it starts on one once it exists.
#[tokio::test(flavor = "multi_thread")]
async fn an_unbound_automatic_sprint_member_is_routed_at_dispatch_or_stops() {
    let fx = fixture(true, true).await;
    fx.event(
        "NATIVE_TASK_SETTINGS",
        json!({"settings":{"mode":"development","language":"en",
            "sprintRoute":{"origin":"automatic","complexity":"high"}},"activation":"initial"}),
    )
    .await;
    assert_eq!(fx.state().await.sprint.as_deref(), Some("high"));
    fx.routes.sprint_sufficient.store(false, Ordering::SeqCst);
    let error = fx
        .runtime
        .coordinator_route(TASK, None)
        .await
        .err()
        .expect("stops");
    assert_eq!(error.code(), "auto_route_unavailable");
    assert!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.is_empty());

    fx.routes.sprint_sufficient.store(true, Ordering::SeqCst);
    let route = fx.runtime.coordinator_route(TASK, None).await.unwrap();
    assert_eq!(route.model, "xr_sprint_high_ok");
    assert_eq!(fx.events("NATIVE_COORDINATOR_ESCALATED").await.len(), 1);
    fx.close().await;
}

/// A coordinator recovery after a health refusal keeps the scope of the retained
/// hold: a hold on one model never becomes an exclusion of its whole account. Only a
/// failure observed at the provider itself rules the connection out.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_never_widens_a_model_hold_to_the_account() {
    for (reason, hold_model) in [
        ("engine_unavailable", None),
        ("engine_quota_exhausted", None),
        ("native_turn_degenerate", Some(Some("xr_balanced_1"))),
        ("connection_unavailable", Some(None)),
        ("authentication", Some(None)),
    ] {
        let fx = fixture(true, true).await;
        assert_eq!(fx.resolved("balanced", true).await, "xr_balanced_1");
        *fx.routes.decision.lock().unwrap() = fallback();
        let failed = session(&fx.root, "xr_balanced_1");
        fx.runtime
            .escalate_coordinator(TASK, &failed, reason)
            .await
            .unwrap()
            .expect("a replacement route");
        let asks = fx.routes.asks.lock().unwrap().clone();
        let holds = asks[0]["holds"].as_array().unwrap();
        match hold_model {
            // The retained holds already carry their own scope: nothing is added.
            None => assert!(holds.is_empty(), "{reason}: {holds:?}"),
            Some(model) => {
                assert_eq!(holds.len(), 1, "{reason}");
                assert_eq!(holds[0]["model"].as_str(), model, "{reason}");
            }
        }
        fx.close().await;
    }
}

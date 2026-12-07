//! A live provider refusal (`Holds`/`Attempt`) is a typed provider limit, never a
//! usage percentage, and provider credits never lift it: not in real automatic
//! selection (`choose_with_context` on the active holds), not in managed
//! admission and not in the reservation recheck. It ends by expiry and its single
//! probe. Usage-based eligibility stays separate. Provider-shaped Codex rollouts,
//! offline: no account, engine or paid call.
use super::{RouteEnvironment, RouteResolver, WorkerRouteContext};
use crate::native_route_hold::{Admission, Attempt, Holds, RouteKey};
use cortex_engine::{LimitKind, ProviderLimit};
use serde_json::{json, Value};
use std::{
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// A rollout line written after the provider's refusal.
const AFTER: &str = "2026-11-12T10:01:00.000Z";

fn unlimited() -> Value {
    json!({"has_credits":true,"unlimited":true,"balance":null})
}
fn nothing() -> Value {
    json!({"has_credits":false,"unlimited":false,"balance":"0"})
}
fn finite() -> Value {
    json!({"has_credits":true,"unlimited":false,"balance":"5000"})
}
/// One rollout line: a plan window (`used`), provider credits, both or only
/// credits, with its own timestamp or none.
fn line(stamp: Option<&str>, used: Option<f64>, credits: Option<Value>) -> Value {
    let mut limits = json!({});
    if let Some(used) = used {
        limits["primary"] = json!({"used_percent":used,"resets_at":4102444800.0});
    }
    if let Some(credits) = credits {
        limits["credits"] = credits;
    }
    let mut line = json!({"payload":{"rate_limits":limits}});
    if let Some(stamp) = stamp {
        line["timestamp"] = json!(stamp);
    }
    line
}
fn key() -> RouteKey {
    RouteKey("codex-acp", "cn_fixture".into(), "sol".into())
}

struct Fixture {
    base: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "hold-supersession-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        for path in [
            "",
            "home",
            "config",
            "config/cortex",
            "state",
            "state/cortex",
            "state/cortex/catalog",
            "state/cortex/catalog/cn_fixture",
            "project",
            "project/.cortex-dev",
            "credentials",
        ] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join(path))
                .unwrap();
        }
        let f = Self { base };
        let mut record = json!({"id":"cn_fixture","engine":"codex-acp","provider":"fixture",
            "endpoint":null,"launch_command":["/bin/true"],"auth_mode":"native_account",
            "qualified":true,"state":"configured",
            "credential_ref":{"kind":"engine_native_dir","path":f.native(),"owned":false},
            "max_concurrent_sessions":4});
        record["approved_fingerprint"] = json!(super::digest(
            &serde_json::to_vec(
                &json!({"engine":record["engine"],"provider":record["provider"],
                "endpoint":record["endpoint"],"launch_command":record["launch_command"]})
            )
            .unwrap()
        ));
        f.write(
            "config/cortex/connections.json",
            &json!({"schema_version":1,"connections":{"cn_fixture":record}}),
        );
        // `sol` is the only route listed for review: a hold on it leaves no route.
        f.write(
            "config/cortex/routing.json",
            &json!({"model_policy_version":2,"enabled":{"codex-acp":["sol"]},
                "models":{"codex-acp":{"auto":["sol"],"tiers":{"sol":["standard","deep"]},
                    "policy":{"sol":{"request_names":["sol"],"preferred_for":["review"]}}}},
                "pin":{}}),
        );
        let mut pairs: Vec<(String, String)> = ["low", "medium", "high", "xhigh", "max", "ultra"]
            .iter()
            .map(|e| ("thought_level".to_owned(), (*e).to_owned()))
            .collect();
        pairs.sort();
        let id = super::catalog_route_id(
            &json!("codex-acp"),
            &json!("cn_fixture"),
            &json!("sol"),
            pairs.clone(),
        );
        f.write(
            "state/cortex/catalog/cn_fixture/cs_fixture.json",
            &json!({"snapshot_id":"cs_fixture","unavailable_reason":null,"entries":[{
                "route":{"id":id,"engine":"codex-acp","connection_id":"cn_fixture","model":"sol",
                    "supported_parameters":pairs},
                "connection_id":"cn_fixture","catalog_snapshot_id":"cs_fixture",
                "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                    "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}}]}),
        );
        f
    }
    fn write(&self, path: &str, value: &Value) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.base.join(path);
        std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    /// The connection's native Codex home (the owner's own Codex runs).
    fn native(&self) -> PathBuf {
        self.base.join("credentials")
    }
    fn rollout(&self, home: &Path, line: &Value) {
        let day = home.join("sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout.jsonl"), line.to_string()).unwrap();
    }
    fn resolver(&self) -> RouteResolver {
        RouteResolver::load(
            &self.base.join("project"),
            &self.base.join("project/.cortex-dev"),
            RouteEnvironment {
                home: self.base.join("home"),
                config: self.base.join("config"),
                state: self.base.join("state"),
                routing_override: None,
            },
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A live hold from a typed refusal, as the launch path records it.
fn hold(limit: ProviderLimit) -> Arc<Holds> {
    let holds = Arc::new(Holds::default());
    Attempt::new(holds.clone(), key()).limited(limit, "refused".into());
    holds
}
/// Real automatic worker/review selection on the active holds.
fn selects(resolver: &RouteResolver, holds: &Holds) -> bool {
    let mut context = WorkerRouteContext {
        held: holds.active_routes(),
        ..Default::default()
    };
    resolver
        .choose_with_context(
            "worker-code-reviewer",
            &json!({}),
            &cortex_core::routing::Evidence::default(),
            false,
            None,
            &mut context,
        )
        .is_ok_and(|s| s.engine() == "codex-acp")
}
fn limit(kind: LimitKind, retry_after_seconds: Option<u32>) -> ProviderLimit {
    ProviderLimit {
        kind,
        retry_after_seconds,
        resets_at_unix_seconds: None,
    }
}

#[test]
fn credits_never_release_a_live_provider_refusal_at_any_entry_point() {
    let f = Fixture::new();
    let resolver = f.resolver();
    // Rollout credits as the pinned client writes them after a refusal, including
    // earlier credits it carries into a newer snapshot: the line proves no fresh
    // provider observation, so none of these shapes may lift the refusal.
    let shapes: Vec<(&str, Option<Value>)> = vec![
        ("unlimited, written after", Some(unlimited())),
        (
            "unlimited carried forward, no credit field renewed",
            Some(unlimited()),
        ),
        ("finite balance", Some(finite())),
        ("no credits", Some(nothing())),
        (
            "contradictory unlimited",
            Some(json!({"has_credits":false,"unlimited":true,"balance":null})),
        ),
        ("no credit signal", None),
    ];
    for (name, credits) in shapes {
        // The plan has room (40%): only the live hold can keep the route out.
        f.rollout(&f.native(), &line(Some(AFTER), Some(40.0), credits));
        assert!(
            selects(&resolver, &Holds::default()),
            "no hold selects: {name}"
        );
        for kind in [LimitKind::Quota, LimitKind::Rate] {
            let holds = hold(limit(kind, None));
            assert!(!selects(&resolver, &holds), "selection {kind:?}: {name}");
            let mut attempt = Attempt::new(holds.clone(), key());
            assert!(
                matches!(attempt.admit(true), Admission::Waiting { .. }),
                "admission {kind:?}: {name}"
            );
            assert!(
                attempt.reservation_gate().lock_ready().is_none(),
                "reservation recheck {kind:?}: {name}"
            );
            assert_eq!(holds.active_routes().len(), 1, "hold kept {kind:?}: {name}");
        }
    }
}

#[test]
fn a_rate_restriction_is_not_released_by_a_later_short_quota_refusal_or_credits() {
    let f = Fixture::new();
    let resolver = f.resolver();
    f.rollout(
        &f.native(),
        &line(Some(AFTER), Some(40.0), Some(unlimited())),
    );
    // Two already-running attempts of one route: a long rate refusal, then a
    // short quota one. The stored kind is now Quota, but the rate deadline still
    // applies, and unlimited credits written after both change nothing.
    let holds = Arc::new(Holds::default());
    Attempt::new(holds.clone(), key()).limited(limit(LimitKind::Rate, Some(600)), "rate".into());
    Attempt::new(holds.clone(), key()).limited(limit(LimitKind::Quota, None), "quota".into());
    assert!(
        !selects(&resolver, &holds),
        "selection keeps the rate deadline"
    );
    let mut attempt = Attempt::new(holds.clone(), key());
    let soon = tokio::time::Instant::now() + Duration::from_secs(500);
    assert!(matches!(
        attempt.admit(true),
        Admission::Waiting { until: Some(at), .. } if at > soon
    ));
    assert!(attempt.reservation_gate().lock_ready().is_none());
}

#[test]
fn unlimited_credits_do_not_stand_in_for_the_single_probe_after_expiry() {
    let f = Fixture::new();
    f.rollout(
        &f.native(),
        &line(Some(AFTER), Some(40.0), Some(unlimited())),
    );
    let holds = hold(limit(LimitKind::Quota, None));
    holds.expire_for_test(&key());
    // An expired hold stays a slot: exactly one launch probes, the other waits.
    let mut probe = Attempt::new(holds.clone(), key());
    let mut other = Attempt::new(holds.clone(), key());
    assert!(matches!(probe.admit(true), Admission::Ready));
    assert!(matches!(
        other.admit(true),
        Admission::Waiting { until: None, .. }
    ));
    assert!(other.reservation_gate().lock_ready().is_none());
    // A refusal while that probe runs keeps the one hold and its probe owner, and
    // nothing else can settle or replace it before the probe resolves.
    let mut running = Attempt::new(holds.clone(), key());
    running.limited(limit(LimitKind::Quota, None), "again".into());
    assert!(matches!(
        other.admit(true),
        Admission::Waiting { until: None, .. }
    ));
    holds.expire_for_test(&key());
    assert!(matches!(
        other.admit(true),
        Admission::Waiting { until: None, .. }
    ));
    assert!(matches!(probe.admit(true), Admission::Ready));
    probe.succeeded();
    assert!(matches!(other.admit(true), Admission::Ready));
}

#[test]
fn usage_eligibility_follows_credits_while_a_refusal_is_a_separate_hold() {
    let f = Fixture::new();
    let resolver = f.resolver();
    // A full plan with unlimited credits is eligible on usage alone...
    f.rollout(
        &f.native(),
        &line(Some(AFTER), Some(100.0), Some(unlimited())),
    );
    assert!(selects(&resolver, &Holds::default()));
    // ...so is a full plan with a positive purchased balance...
    f.rollout(
        &f.native(),
        &line(Some(AFTER), Some(100.0), Some(finite())),
    );
    assert!(selects(&resolver, &Holds::default()));
    // ...a full plan without credits is not...
    for credits in [Some(nothing()), None] {
        f.rollout(&f.native(), &line(Some(AFTER), Some(100.0), credits));
        assert!(!selects(&resolver, &Holds::default()));
    }
    // ...and the typed refusal holds the covered route regardless.
    f.rollout(
        &f.native(),
        &line(Some(AFTER), Some(100.0), Some(unlimited())),
    );
    assert!(!selects(&resolver, &hold(limit(LimitKind::Quota, None))));
}

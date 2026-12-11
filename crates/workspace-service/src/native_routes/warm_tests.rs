//! Route affinity for a warm session: among routes the owner's rules already allow for
//! a node, the one that can continue a saved engine session of an earlier node wins
//! the tie, and a route outside the allowed pool never does. Offline: no engine,
//! account or paid call.
use super::{RouteEnvironment, RouteResolver, WorkerRouteContext};
use cortex_core::session_resume::{Candidate, Kind};
use serde_json::{json, Value};
use std::{os::unix::fs::DirBuilderExt, path::PathBuf};

struct Fixture {
    base: PathBuf,
}
impl Fixture {
    fn new(models: &[&str]) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "warm-routes-{}-{}",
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
            "credential_ref":{"kind":"engine_native_dir","path":f.base.join("credentials"),"owned":false},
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
        let tiers: serde_json::Map<String, Value> = models
            .iter()
            .map(|m| ((*m).to_owned(), json!(["standard"])))
            .collect();
        f.write(
            "config/cortex/routing.json",
            &json!({"model_policy_version":2,"enabled":{"codex-acp":models},
                "models":{"codex-acp":{"auto":models,"tiers":tiers}},"pin":{}}),
        );
        let mut pairs: Vec<(String, String)> = ["low", "medium", "high", "xhigh", "max", "ultra"]
            .iter()
            .map(|e| ("thought_level".to_owned(), (*e).to_owned()))
            .collect();
        pairs.sort();
        let entries: Vec<Value> = models
            .iter()
            .map(|m| {
                let id = super::catalog_route_id(
                    &json!("codex-acp"),
                    &json!("cn_fixture"),
                    &json!(m),
                    pairs.clone(),
                );
                json!({"route":{"id":id,"engine":"codex-acp","connection_id":"cn_fixture","model":m,
                        "supported_parameters":pairs},
                    "connection_id":"cn_fixture","catalog_snapshot_id":"cs_fixture",
                    "context_window_tokens":200000,
                    "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                        "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}})
            })
            .collect();
        f.write(
            "state/cortex/catalog/cn_fixture/cs_fixture.json",
            &json!({"snapshot_id":"cs_fixture","unavailable_reason":null,"entries":entries}),
        );
        f
    }
    fn write(&self, path: &str, value: &Value) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.base.join(path);
        std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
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

fn warm(model: &str, effort: Option<&str>, tokens: Option<u64>, basis: &'static str) -> Candidate {
    Candidate {
        kind: Kind::DependencyNode,
        session: "S1".into(),
        holder_assignment: "a1".into(),
        engine: "codex-acp".into(),
        model: model.into(),
        parameters: effort.map_or(json!({}), |e| json!({"thought_level":e})),
        cwd: None,
        worktree: None,
        profile: None,
        read_only: Some(false),
        instructions_sha256: None,
        stable_instructions_sha256: None,
        context_tokens: tokens,
        context_basis: tokens.map(|_| basis),
    }
}

/// The selection of one backend node with the given warm sessions.
fn choose(resolver: &RouteResolver, warm: Vec<Candidate>) -> (String, Option<String>, Value) {
    let mut context = WorkerRouteContext {
        warm,
        ..Default::default()
    };
    let selected = resolver
        .choose_with_context(
            "worker-backend-dev",
            &json!({}),
            &cortex_core::routing::Evidence::default(),
            false,
            None,
            &mut context,
        )
        .unwrap();
    (
        selected.model().to_owned(),
        selected.parameters.get("thought_level").cloned(),
        selected.decision,
    )
}

#[test]
fn a_route_that_can_continue_a_saved_session_wins_the_tie() {
    let f = Fixture::new(&["alpha", "beta"]);
    let resolver = f.resolver();
    let (first, effort, cold) = choose(&resolver, Vec::new());
    let other = if first == "alpha" { "beta" } else { "alpha" };
    assert_eq!(cold["decided_by"], "engine_order", "{cold}");
    assert!(cold.get("warm_session").is_none());
    // The other model holds a small saved session at the effort the node would run at.
    let (model, _, decision) = choose(
        &resolver,
        vec![warm(other, effort.as_deref(), Some(30_000), "reported")],
    );
    assert_eq!(model, other, "{decision}");
    assert_eq!(decision["decided_by"], "warm_session", "{decision}");
    assert_eq!(decision["warm_session"]["kind"], "dependency_node");
    assert_eq!(decision["warm_session"]["from_assignment"], "a1");
    assert_eq!(decision["warm_session"]["context_basis"], "reported");
}

#[test]
fn a_warm_session_never_admits_a_route_or_fits_a_window_it_does_not() {
    let f = Fixture::new(&["alpha", "beta"]);
    let resolver = f.resolver();
    let (first, effort, _) = choose(&resolver, Vec::new());
    let other = if first == "alpha" { "beta" } else { "alpha" };
    // A model outside the allowed pool, and a session too large for the route's window
    // (200k: 30k estimated is fine, 170k leaves no room for the brief and the margin).
    let outside = warm("gamma", effort.as_deref(), Some(1_000), "reported");
    let big = warm(other, effort.as_deref(), Some(170_000), "estimated");
    let other_effort = warm(other, Some("not-the-effort"), Some(1_000), "reported");
    for candidates in [vec![outside], vec![big], vec![other_effort]] {
        let (model, _, decision) = choose(&resolver, candidates);
        assert_eq!(model, first, "{decision}");
        assert_eq!(decision["decided_by"], "engine_order", "{decision}");
        assert_eq!(decision["warm_session"]["available"], false, "{decision}");
    }
}

//! Domain service (pure): picks a concrete `Route` from routing settings + connections.
//!
//! Semantics (compatible subset of the source): candidates = per provider, `models.<engine>.auto`
//! order, filtered by `enabled`, `deny` globs (matched against `engine/model`), a connection for the
//! engine and the avoid list; the model must be placed in the requested tier (falling back to higher
//! tiers, then lower ones). Models whose `preferred_for` contains the work kind win. Effort comes from
//! `tier_efforts[tier].min` (`.max` for high complexity) clamped to `[effort_floor, max_effort]`
//! and snapped onto `effort_ladder` when present. `request_names` found in the pinned text pin the model.
use super::value::{Effort, Route, Tier};
use crate::planning::{Complexity, PlanNode, Role};
use crate::settings::{Connections, Defaults, ModelPolicy, Routing};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RouteError {
    #[error("no usable route for tier {tier} (work kind: {work_kind})")]
    NoRoute { tier: String, work_kind: String },
    #[error("no usable coordinator route")]
    NoCoordinator,
}

#[derive(Debug, Clone, Default)]
pub struct RouteRequest<'a> {
    pub role: Option<Role>,
    pub work_kind: Option<&'a str>,
    pub tier: Option<Tier>,
    pub complexity: Complexity,
    pub avoid: Vec<Route>,
    /// Task goal text; `request_names` of a model found here pin that model.
    pub pinned_text: Option<&'a str>,
    /// Restrict to an engine (plan node `model: "engine"` or `"engine/model"`).
    pub engine: Option<&'a str>,
    pub model: Option<&'a str>,
}

impl<'a> RouteRequest<'a> {
    /// Build a request from a plan node. `model` may be `auto`, a tier name, `engine`, or `engine/model`.
    pub fn for_node(node: &'a PlanNode, avoid: Vec<Route>, pinned_text: Option<&'a str>) -> Self {
        let mut r = RouteRequest {
            role: Some(node.role()),
            work_kind: node.work_kind(),
            complexity: node.complexity(),
            avoid,
            pinned_text,
            ..Default::default()
        };
        match node.model() {
            None | Some("auto") => {}
            Some(m) => {
                if let Ok(t) = m.parse::<Tier>() {
                    r.tier = Some(t);
                } else if let Some((e, model)) = m.split_once('/') {
                    r.engine = Some(e);
                    r.model = Some(model);
                } else {
                    r.engine = Some(m);
                }
            }
        }
        r
    }

    /// Tier when none was requested: explorers are light, general nodes standard; high complexity goes up one tier.
    fn effective_tier(&self) -> Tier {
        if let Some(t) = self.tier {
            return t;
        }
        match (self.role, self.complexity) {
            (Some(Role::Explorer), Complexity::High) => Tier::Standard,
            (Some(Role::Explorer), _) => Tier::Light,
            (_, Complexity::Low) => Tier::Standard,
            (_, Complexity::Normal) => Tier::Standard,
            (_, Complexity::High) => Tier::Deep,
        }
    }
}

pub struct RouteResolver<'a> {
    routing: &'a Routing,
    connections: &'a Connections,
}

/// `*` matches any run of characters (including `/`).
fn glob_match(pat: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), text.chars().collect());
    fn go(p: &[char], t: &[char]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some(('*', rest)) => (0..=t.len()).any(|i| go(rest, &t[i..])),
            Some((c, rest)) => t.split_first().is_some_and(|(x, tr)| x == c && go(rest, tr)),
        }
    }
    go(&p, &t)
}

struct Candidate<'r> {
    engine: &'r str,
    model: &'r str,
    policy: Option<&'r ModelPolicy>,
}

impl<'a> RouteResolver<'a> {
    pub fn new(routing: &'a Routing, connections: &'a Connections) -> Self {
        Self { routing, connections }
    }

    fn denied(&self, engine: &str, model: &str) -> bool {
        let key = format!("{engine}/{model}");
        self.routing.deny.iter().any(|d| glob_match(d, &key))
    }

    /// Whether `engine/model` may be used at all (provider, enabled, not denied, connection present).
    fn usable(&self, engine: &str, model: &str) -> bool {
        self.routing.providers.iter().any(|p| p == engine)
            && self.routing.enabled.get(engine).is_some_and(|m| m.iter().any(|x| x == model))
            && !self.denied(engine, model)
            && self.connections.for_engine(engine).is_some()
    }

    fn candidates(&self) -> Vec<Candidate<'a>> {
        let mut out = vec![];
        for engine in &self.routing.providers {
            let Some(em) = self.routing.models.get(engine) else { continue };
            for model in &em.auto {
                if self.usable(engine, model) {
                    out.push(Candidate { engine, model, policy: em.policy.get(model) });
                }
            }
        }
        out
    }

    fn tiers_of(&self, engine: &str, model: &str) -> Vec<Tier> {
        self.routing
            .models
            .get(engine)
            .and_then(|m| m.tiers.get(model))
            .map(|t| t.items().into_iter().filter_map(|s| s.parse().ok()).collect())
            .unwrap_or_default()
    }

    fn effort_for(&self, c: &Candidate, tier: Tier, complexity: Complexity) -> Effort {
        let policy = c.policy;
        let parse = |s: &Option<String>| s.as_deref().and_then(|s| s.parse::<Effort>().ok());
        let floor = policy.and_then(|p| parse(&p.effort_floor)).unwrap_or(Effort::Low);
        let ceiling = policy.and_then(|p| parse(&p.max_effort)).unwrap_or(Effort::Max);
        let range = policy.and_then(|p| p.tier_efforts.as_ref()).and_then(|t| t.get(tier.as_str()));
        let wanted = match range {
            Some(r) => {
                let pick = if complexity == Complexity::High { &r.max } else { &r.min };
                pick.parse().unwrap_or(Effort::Medium)
            }
            None => Effort::Medium,
        };
        let clamped = wanted.clamp_to(floor, ceiling);
        match policy.and_then(|p| p.effort_ladder.as_ref()) {
            Some(l) => {
                let ladder: Vec<Effort> = l.iter().filter_map(|s| s.parse().ok()).collect();
                ladder.iter().copied().filter(|e| *e >= clamped).min().or(ladder.last().copied()).unwrap_or(clamped)
            }
            None => clamped,
        }
    }

    fn route_of(&self, c: &Candidate, tier: Tier, complexity: Complexity) -> Option<Route> {
        Route::new(c.engine, c.model, self.effort_for(c, tier, complexity)).ok()
    }

    pub fn resolve(&self, req: &RouteRequest) -> Result<Route, RouteError> {
        let want = req.effective_tier();
        let all = self.candidates();
        let allowed = |c: &Candidate| {
            req.engine.is_none_or(|e| e == c.engine)
                && req.model.is_none_or(|m| m == c.model)
                && !req.avoid.iter().any(|a| a.engine() == c.engine && a.model() == c.model)
        };

        // 1. model pinned by name in the task text
        if let Some(text) = req.pinned_text {
            let lower = text.to_lowercase();
            for c in all.iter().filter(|c| allowed(c)) {
                let names = c.policy.and_then(|p| p.request_names.as_ref());
                if names.is_some_and(|n| n.iter().any(|x| lower.contains(&x.to_lowercase()))) {
                    let tier = self.tiers_of(c.engine, c.model).into_iter().find(|t| *t == want).unwrap_or(want);
                    if let Some(r) = self.route_of(c, tier, req.complexity) {
                        return Ok(r);
                    }
                }
            }
        }

        // 2. tier search: requested tier, then higher tiers, then lower ones
        let mut order = vec![want];
        let all_tiers = [Tier::Light, Tier::Standard, Tier::Deep, Tier::Flagship];
        order.extend(all_tiers.iter().copied().filter(|t| *t > want));
        order.extend(all_tiers.iter().rev().copied().filter(|t| *t < want));
        for tier in order {
            let in_tier: Vec<&Candidate> =
                all.iter().filter(|c| allowed(c) && self.tiers_of(c.engine, c.model).contains(&tier)).collect();
            let preferred = req.work_kind.and_then(|wk| {
                in_tier.iter().find(|c| c.policy.and_then(|p| p.preferred_for.as_ref()).is_some_and(|l| l.iter().any(|x| x == wk)))
            });
            if let Some(c) = preferred.or(in_tier.first()) {
                if let Some(r) = self.route_of(c, tier, req.complexity) {
                    return Ok(r);
                }
            }
        }
        Err(RouteError::NoRoute { tier: want.to_string(), work_kind: req.work_kind.unwrap_or("-").to_string() })
    }

    /// The first coordinator candidate (see `coordinator_candidates`).
    pub fn coordinator(&self, defaults: &Defaults) -> Result<Route, RouteError> {
        self.coordinator_candidates(defaults).into_iter().next().ok_or(RouteError::NoCoordinator)
    }

    /// Ordered coordinator candidates: the default first, then `coordinator_models` in order; unusable
    /// (not enabled, denied, no connection) and duplicate entries are skipped.
    pub fn coordinator_candidates(&self, defaults: &Defaults) -> Vec<Route> {
        let mut out: Vec<Route> = vec![];
        let mut push = |r: Route| {
            if !out.iter().any(|o| o.engine() == r.engine() && o.model() == r.model()) {
                out.push(r);
            }
        };
        if let Some(d) = defaults.coordinator() {
            if self.usable(&d.engine, &d.model) {
                let policy = self.routing.models.get(&d.engine).and_then(|m| m.policy.get(&d.model));
                let c = Candidate { engine: &d.engine, model: &d.model, policy };
                let effort = match d.effort() {
                    Some(e) => self.clamp(&c, e),
                    None => self.effort_for(&c, Tier::Flagship, Complexity::Normal),
                };
                if let Ok(r) = Route::new(&d.engine, &d.model, effort) {
                    push(r);
                }
            }
        }
        for cm in &self.routing.coordinator_models {
            if !self.usable(&cm.engine, &cm.model) {
                continue;
            }
            let min = cm.tiers.values().next().and_then(|r| r.min.parse::<Effort>().ok()).unwrap_or(Effort::Medium);
            let policy = self.routing.models.get(&cm.engine).and_then(|m| m.policy.get(&cm.model));
            let c = Candidate { engine: &cm.engine, model: &cm.model, policy };
            if let Ok(r) = Route::new(&cm.engine, &cm.model, self.clamp(&c, min)) {
                push(r);
            }
        }
        out
    }

    fn clamp(&self, c: &Candidate, e: Effort) -> Effort {
        let parse = |s: &Option<String>| s.as_deref().and_then(|s| s.parse::<Effort>().ok());
        let floor = c.policy.and_then(|p| parse(&p.effort_floor)).unwrap_or(Effort::Low);
        let ceiling = c.policy.and_then(|p| parse(&p.max_effort)).unwrap_or(Effort::Max);
        e.clamp_to(floor, ceiling)
    }
}

pub fn coordinator_route(routing: &Routing, connections: &Connections, defaults: &Defaults) -> Result<Route, RouteError> {
    RouteResolver::new(routing, connections).coordinator(defaults)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx<T: serde::de::DeserializeOwned>(name: &str) -> T {
        let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }
    fn setup() -> (Routing, Connections, Defaults) {
        (fx("routing.json"), fx("connections.json"), fx("defaults.json"))
    }

    #[test]
    fn glob() {
        assert!(glob_match("opencode/*", "opencode/openkodo/glm"));
        assert!(!glob_match("opencode/*", "codex-acp/x"));
        assert!(glob_match("*", "x") && glob_match("a*c", "abbc") && !glob_match("a*c", "abd"));
    }

    #[test]
    fn real_coordinator_is_opus_medium() {
        let (r, c, d) = setup();
        let route = coordinator_route(&r, &c, &d).unwrap();
        assert_eq!((route.engine(), route.model(), route.effort()), ("claude-agent-acp", "opus", Effort::Medium));
    }

    #[test]
    fn coordinator_falls_back_to_coordinator_models() {
        let (r, mut c, mut d) = setup();
        // default engine has no connection -> first usable coordinator_models entry
        c.connections.retain(|_, v| v.engine != "claude-agent-acp");
        let route = coordinator_route(&r, &c, &d).unwrap();
        assert_eq!((route.engine(), route.model()), ("codex-acp", "gpt-6.2-astra"));
        // default coordinator effort is clamped into the model range
        d.defaults.coordinator.as_mut().unwrap().parameters.as_mut().unwrap().insert("thought_level".into(), "max".into());
        let (_, c2, _) = setup();
        assert_eq!(coordinator_route(&r, &c2, &d).unwrap().effort(), Effort::Xhigh);
        c.connections.clear();
        assert_eq!(coordinator_route(&r, &c, &d), Err(RouteError::NoCoordinator));
    }

    fn ids(v: &[Route]) -> Vec<(String, String)> {
        v.iter().map(|r| (r.engine().to_string(), r.model().to_string())).collect()
    }
    fn pair(e: &str, m: &str) -> (String, String) {
        (e.into(), m.into())
    }

    #[test]
    fn coordinator_candidates_are_default_first_then_coordinator_models_in_order_without_duplicates() {
        let (r, c, d) = setup();
        let list = RouteResolver::new(&r, &c).coordinator_candidates(&d);
        // opencode/nexum/... is not a usable provider/model in the fixture and must be skipped
        assert_eq!(
            ids(&list),
            vec![pair("claude-agent-acp", "opus"), pair("codex-acp", "gpt-6.2-astra"), pair("codex-acp", "gpt-6.2-sol"), pair("claude-agent-acp", "sonnet")]
        );
        assert_eq!(list[0].effort(), Effort::Medium, "default coordinator keeps its configured effort");
    }

    #[test]
    fn coordinator_candidates_skip_unconnected_and_denied_models() {
        let (mut r, mut c, d) = setup();
        r.deny.push("codex-acp/gpt-6.2-astra".into());
        c.connections.retain(|_, v| v.engine != "claude-agent-acp");
        let list = RouteResolver::new(&r, &c).coordinator_candidates(&d);
        assert_eq!(ids(&list), vec![pair("codex-acp", "gpt-6.2-sol")]);
        c.connections.clear();
        assert!(RouteResolver::new(&r, &c).coordinator_candidates(&d).is_empty());
    }

    #[test]
    fn coordinator_candidates_lead_with_the_default_even_when_it_is_not_in_coordinator_models() {
        let (r, c, mut d) = setup();
        d.defaults.coordinator.as_mut().unwrap().model = "haiku".into();
        let list = RouteResolver::new(&r, &c).coordinator_candidates(&d);
        assert_eq!(ids(&list)[0], pair("claude-agent-acp", "haiku"));
        assert_eq!(list.len(), 5);
    }

    #[test]
    fn coordinator_is_the_first_candidate() {
        let (r, c, d) = setup();
        let res = RouteResolver::new(&r, &c);
        assert_eq!(res.coordinator(&d).unwrap(), res.coordinator_candidates(&d)[0]);
    }

    #[test]
    fn light_investigation_route_is_light_tier_preferred_and_avoidable() {
        let (r, c, _) = setup();
        let res = RouteResolver::new(&r, &c);
        let req = |avoid| RouteRequest { tier: Some(Tier::Light), work_kind: Some("investigation"), avoid, ..Default::default() };
        let first = res.resolve(&req(vec![])).unwrap();
        // haiku: light tier, preferred for investigation, effort ladder starts at high
        assert_eq!((first.engine(), first.model(), first.effort()), ("claude-agent-acp", "haiku", Effort::High));
        let second = res.resolve(&req(vec![first])).unwrap();
        assert_eq!((second.engine(), second.model()), ("codex-acp", "gpt-6-luna"));
    }

    #[test]
    fn opencode_is_never_selected_even_if_provider_and_connected() {
        let (mut r, c, _) = setup();
        r.providers.insert(0, "opencode".into());
        r.enabled.get_mut("opencode").unwrap().push("nexum/qwen-4-max".into());
        let res = RouteResolver::new(&r, &c);
        for tier in [Tier::Light, Tier::Standard, Tier::Deep, Tier::Flagship] {
            for wk in [None, Some("investigation"), Some("implementation_backend")] {
                let route = res.resolve(&RouteRequest { tier: Some(tier), work_kind: wk, ..Default::default() }).unwrap();
                assert_ne!(route.engine(), "opencode");
            }
        }
    }

    #[test]
    fn standard_implementation_prefers_matching_work_kind_and_clamps_effort() {
        let (r, c, _) = setup();
        let res = RouteResolver::new(&r, &c);
        let route = res.resolve(&RouteRequest { tier: Some(Tier::Standard), work_kind: Some("implementation_backend"), ..Default::default() }).unwrap();
        assert_eq!(route.model(), "sonnet");
        assert_eq!(route.effort(), Effort::Medium);
        let high = res.resolve(&RouteRequest { tier: Some(Tier::Standard), work_kind: Some("implementation_backend"), complexity: Complexity::High, ..Default::default() }).unwrap();
        assert_eq!(high.effort(), Effort::High);
    }

    #[test]
    fn request_names_pin_model() {
        let (r, c, _) = setup();
        let res = RouteResolver::new(&r, &c);
        let route = res.resolve(&RouteRequest { tier: Some(Tier::Light), pinned_text: Some("please use Opus for the design"), ..Default::default() }).unwrap();
        assert_eq!(route.model(), "opus");
        let route = res.resolve(&RouteRequest { tier: Some(Tier::Light), pinned_text: Some("use ОПУС"), ..Default::default() }).unwrap();
        assert_eq!(route.model(), "opus");
    }

    #[test]
    fn engine_restriction_and_tier_fallback() {
        let (r, c, _) = setup();
        let res = RouteResolver::new(&r, &c);
        let route = res.resolve(&RouteRequest { tier: Some(Tier::Light), engine: Some("codex-acp"), ..Default::default() }).unwrap();
        assert_eq!(route.engine(), "codex-acp");
        assert_eq!(route.model(), "gpt-6-luna");
        let none = res.resolve(&RouteRequest { engine: Some("ghost"), ..Default::default() });
        assert!(matches!(none, Err(RouteError::NoRoute { .. })));
    }

    #[test]
    fn node_without_explicit_tier_maps_by_role_and_complexity() {
        let (r, c, _) = setup();
        let res = RouteResolver::new(&r, &c);
        let node = |role: &str, cx: &str, model: &str| -> PlanNode {
            serde_json::from_value(serde_json::json!({"id":"a","role":role,"objective":"o","scope":["x"],"complexity":cx,"model":model,"work_kind":"investigation"})).unwrap()
        };
        let explorer = node("explorer", "normal", "auto");
        let rq = RouteRequest::for_node(&explorer, vec![], None);
        assert_eq!(rq.effective_tier(), Tier::Light);
        assert!(res.resolve(&rq).is_ok());
        let general_high = node("general", "high", "auto");
        assert_eq!(RouteRequest::for_node(&general_high, vec![], None).effective_tier(), Tier::Deep);
        let named = node("general", "low", "deep");
        assert_eq!(RouteRequest::for_node(&named, vec![], None).effective_tier(), Tier::Deep);
        let pinned = node("general", "low", "codex-acp/gpt-6.2-sol");
        let route = res.resolve(&RouteRequest::for_node(&pinned, vec![], None)).unwrap();
        assert_eq!((route.engine(), route.model()), ("codex-acp", "gpt-6.2-sol"));
    }
}

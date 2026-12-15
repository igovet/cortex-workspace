//! Settings-only route menu and deterministic policy ranking (rank v16: the
//! v15 order with observed cost as the usage tie-break, see `auto_policy`).
use super::{contains, read, refuse, Candidate, RouteResolver, SelectedRoute, WorkerRouteContext};
use cortex_core::{routing::Evidence, CoreError, CoreResult};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// One request for an automatic coordinator route (`RouteResolver::coordinator_route`).
pub(crate) struct CoordinatorAsk<'a> {
    pub classification: &'a super::auto_policy::Classification,
    pub strategy: super::auto_policy::Strategy,
    /// Whether escalation can recover an under-estimate.
    pub adaptive: bool,
    /// The user explicitly asked for a flagship pair.
    pub flagship_requested: bool,
    /// Recorded in the resolution: `auto`, `sprint`, ...
    pub source: &'a str,
    /// The retained availability holds the choice must respect (a held route is
    /// never picked). `None` only where no task evidence exists yet: the first
    /// resolution of a task and a sprint's route.
    pub holds: Option<&'a Evidence>,
}
/// The selectable pairs of the coordinator pool (`RouteResolver::coordinator_pairs`).
pub(super) struct CoordinatorPairs<'a> {
    /// The route and effort name of each choice (`None`: the route has no effort selector).
    pub pairs: Vec<(&'a Candidate, Option<&'static str>)>,
    pub choices: Vec<super::auto_policy::Choice>,
    /// Pairs of providers that are exhausted right now.
    pub blocked: Vec<super::auto_policy::Choice>,
}
/// The effort an automatic worker or review route would run at on one tier, and
/// what the pair is worth against what the role's own tier asks.
#[derive(Clone, Debug)]
struct Planned {
    /// `None`: the route has no effort selector.
    effort: Option<String>,
    /// The effort the work was planned at (complexity, ladder, review target).
    target: String,
    capability: u32,
    required: u32,
    /// The effort is not below the planned target (a route without an effort
    /// selector has no effort to fall short).
    floor_met: bool,
    /// Every sufficient effort of the pair's model on this placement has an observed
    /// cost. The chosen effort being priced is not enough: a priced winner among
    /// unpriced siblings was never compared with them (the cold-start rule keeps the
    /// lowest sufficient effort then), so it must not stand for a fully observed tier.
    fully_priced: bool,
}
impl Planned {
    /// The pair reaches what the role's tier asks and does not run below the
    /// planned effort.
    fn sufficient(&self) -> bool {
        self.capability >= self.required && self.floor_met
    }
}
const TIERS: [&str; 4] = ["flagship", "deep", "standard", "light"];
const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
const KINDS: [&str; 13] = [
    "implementation_backend",
    "implementation_frontend",
    "implementation_frontend_design",
    "operations",
    "debugging",
    "testing",
    "investigation",
    "review",
    "design",
    "writing",
    "planning",
    "analysis",
    "consultation",
];
const ROLES: [&str; 23] = [
    "accessibility-auditor",
    "accessibility-fixer",
    "architect",
    "backend-dev",
    "build-verification",
    "code-reviewer",
    "data-engineer",
    "database-architect",
    "debugger",
    "devops-engineer",
    "explorer",
    "frontend-dev",
    "fullstack-dev",
    "general",
    "mobile-dev",
    "performance-engineer",
    "planner",
    "qa-engineer",
    "refactorer",
    "security-auditor",
    "senior-consultant",
    "technical-writer",
    "ux-designer",
];
pub(super) use cortex_core::scheduler::role_kind;
/// Rank independence and reruns only after the routing policy has selected the
/// authorized review pool. The dominant author is the one with the most changed
/// files (first in plan order on a tie).
fn review_candidates<'a>(
    usable: &mut Vec<(&'a Candidate, Option<f64>)>,
    node: &Value,
    listed_pool: bool,
) -> Value {
    let authors: Vec<&Value> = node["avoid_routes"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let models: BTreeSet<&str> = authors.iter().filter_map(|a| a["model"].as_str()).collect();
    // The first author with the most changed files (`max_by_key` keeps the last of equals).
    let dominant = authors
        .iter()
        .enumerate()
        .max_by_key(|(i, a)| (a["changes"].as_i64().unwrap_or(0), usize::MAX - i))
        .map(|(_, a)| *a);
    let previous: BTreeSet<&str> = node["previous_reviewers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["model"].as_str())
        .collect();
    let rule = if !listed_pool {
        // This can only be non-mandatory work classified as review with no list.
        if !models.is_empty() && usable.iter().any(|(c, _)| !models.contains(c.model())) {
            usable.retain(|(c, _)| !models.contains(c.model()));
            let engines: BTreeSet<_> = authors
                .iter()
                .filter_map(|a| a["engine"].as_str())
                .collect();
            if usable.iter().any(|(c, _)| !engines.contains(c.engine())) {
                usable.retain(|(c, _)| !engines.contains(c.engine()));
            }
        }
        "no_review_preferred_model"
    } else if usable.iter().any(|(c, _)| !models.contains(c.model())) {
        usable.retain(|(c, _)| !models.contains(c.model()));
        if models.is_empty() {
            "no_authors"
        } else {
            "different_from_all_authors"
        }
    } else if let Some(d) = dominant.filter(|d| {
        usable
            .iter()
            .any(|(c, _)| Some(c.model()) != d["model"].as_str())
    }) {
        usable.retain(|(c, _)| Some(c.model()) != d["model"].as_str());
        if usable
            .iter()
            .any(|(c, _)| Some(c.engine()) != d["engine"].as_str())
        {
            usable.retain(|(c, _)| Some(c.engine()) != d["engine"].as_str());
        }
        "different_from_dominant_author"
    } else {
        "same_model_fresh_session"
    };
    let avoided_previous = !previous.is_empty()
        && usable.iter().any(|(c, _)| !previous.contains(c.model()))
        && usable.iter().any(|(c, _)| previous.contains(c.model()));
    if avoided_previous {
        usable.retain(|(c, _)| !previous.contains(c.model()));
    }
    let (rerun, effort) = review_effort(node);
    json!({
        "rule": rule,
        "authors": authors.iter().map(|a| json!({"node":a["node"],"engine":a["engine"],"model":a["model"],"changes":a["changes"]})).collect::<Vec<_>>(),
        "dominant_author": dominant.map(|d| json!({"node":d["node"],"engine":d["engine"],"model":d["model"]})),
        "kept": usable.iter().map(|(c, _)| format!("{}/{}", c.engine(), c.model())).collect::<Vec<_>>(),
        "rerun": rerun,
        "avoided_previous_reviewer": avoided_previous,
        "effort_target": effort,
    })
}
fn complexity_effort_index(complexity: &str) -> usize {
    match complexity {
        "low" => 0,
        "high" => 2,
        _ => 1,
    }
}

fn review_effort(node: &Value) -> (u64, &'static str) {
    let rerun = node["review_rerun"].as_u64().unwrap_or(0);
    let base = complexity_effort_index(node["complexity"].as_str().unwrap_or("normal"));
    (
        rerun,
        EFFORTS[base + rerun.min((EFFORTS.len() - 1 - base) as u64) as usize],
    )
}
fn base_tier(role: &str) -> usize {
    match role.trim_start_matches("worker-") {
        "architect" | "database-architect" | "security-auditor" | "senior-consultant" => 1,
        "explorer" => 3,
        _ => 2,
    }
}
fn role_tier(role: &str, complexity: &str, escalated: bool) -> usize {
    if role.trim_start_matches("worker-") == "explorer" {
        // Escalation increases effort, not the explorer's complexity tier.
        return if complexity == "high" { 2 } else { 3 };
    }
    let shift = match complexity {
        "low" => 1,
        "high" => -1,
        _ => 0,
    };
    let i = base_tier(role) as i32 + shift - i32::from(escalated);
    i.clamp(if escalated { 0 } else { 1 }, 3) as usize
}

fn node_tier(node: &Value, role: &str, complexity: &str, escalated: bool) -> usize {
    if !cortex_core::lifecycle::plan::PLANNABLE_ROLES.contains(&role.trim_start_matches("worker-"))
        && node["competencies"].as_array().is_none_or(Vec::is_empty)
    {
        return role_tier(role, complexity, escalated);
    }
    let target: usize = match complexity {
        "low" => 3,
        "high" => 1,
        _ => 2,
    };
    target - usize::from(escalated)
}
fn kind_in(v: &Value, kind: &str) -> bool {
    contains(v, kind) || (kind.starts_with("implementation_") && contains(v, "implementation"))
}
fn kinds(v: &Value) -> Vec<String> {
    let mut result = BTreeSet::new();
    for k in v.as_array().into_iter().flatten().filter_map(Value::as_str) {
        if k == "implementation" {
            result.extend(KINDS[..3].iter().map(|s| s.to_string()));
        } else {
            result.insert(k.into());
        }
    }
    result.into_iter().collect()
}
fn label(c: &Candidate) -> String {
    format!("{}/{}", c.engine(), c.model())
}
fn tiers(v: &Value) -> Vec<&str> {
    TIERS
        .into_iter()
        .filter(|t| v.as_str() == Some(t) || contains(v, t))
        .collect()
}
/// The consultant has its own `consultation` work kind. Until an owner list names
/// it, the consultant keeps using the `design` list so older settings still work.
fn effective_kind<'a>(rules: &Value, role: &str, node: &'a Value) -> &'a str {
    match role.trim_start_matches("worker-") {
        "code-reviewer" => "review",
        "senior-consultant" => {
            let listed = rules["models"].as_object().is_some_and(|engines| {
                engines.values().any(|engine| {
                    engine["policy"].as_object().is_some_and(|models| {
                        models
                            .values()
                            .any(|p| kind_in(&p["preferred_for"], "consultation"))
                    })
                })
            });
            if listed {
                "consultation"
            } else {
                "design"
            }
        }
        _ => node["work_kind"].as_str().unwrap_or(role_kind(role)),
    }
}

fn tier_order(tier: usize) -> &'static [&'static str] {
    match tier {
        0 => &TIERS,
        1 => &["deep", "standard", "light"],
        2 => &["standard", "deep", "light"],
        _ => &["light", "standard", "deep"],
    }
}

fn provider_unavailability(event: &Value) -> Option<&'static str> {
    match event["reason"].as_str()? {
        "engine_authentication_required" => Some("engine_authentication_required"),
        "engine_quota_exhausted" | "provider_quota_limited" => Some("quota_exhausted"),
        "provider_rate_limited" | "native_provider_temporarily_limited" => Some("provider_hold"),
        "route_failure" | "provider_error" | "provider_outage" | "provider_unavailable" => {
            Some("provider_route_failure")
        }
        _ => None,
    }
}

pub(super) fn hot(used: Option<f64>) -> bool {
    used.is_some_and(|n| n >= 95.0)
}

/// What one selection pass observes of the providers: the cached observation of
/// each connection, read once however many models of that account the pass ranks,
/// and the one clock every window and every credit of the pass is judged on.
struct Pass {
    now: f64,
    observed: std::collections::BTreeMap<String, Value>,
}
thread_local! {
    /// The selection pass running on this thread (`RouteResolver::deciding`); `None`
    /// for a projection or a passive reader, which reads the cache as it finds it.
    static PASS: std::cell::RefCell<Option<Pass>> = const { std::cell::RefCell::new(None) };
}
/// Ends the selection pass of this thread, also when the decision panics.
struct PassScope;
impl Drop for PassScope {
    fn drop(&mut self) {
        PASS.with(|pass| *pass.borrow_mut() = None);
    }
}
/// The clock of the running pass, else the system clock.
fn pass_now() -> f64 {
    PASS.with(|pass| pass.borrow().as_ref().map(|p| p.now))
        .unwrap_or_else(now)
}
/// The same clock for the working-time windows (`availability`), so a decision
/// judges every route's window on the one instant it judges its usage on.
pub(super) fn pass_clock() -> f64 {
    pass_now()
}
/// The observation of `connection` this pass already read.
fn pass_observation(connection: &str) -> Option<Value> {
    PASS.with(|pass| {
        pass.borrow()
            .as_ref()
            .and_then(|p| p.observed.get(connection).cloned())
    })
}
fn pass_remember(connection: &str, observation: &Value) {
    PASS.with(|pass| {
        if let Some(p) = pass.borrow_mut().as_mut() {
            p.observed
                .insert(connection.to_owned(), observation.clone());
        }
    });
}
/// The limit scopes of one provider observation: each entry of its `scopes` list
/// (a Codex rollout read, its CLI cache windows joined to the default scope only),
/// else the observation itself as the one undivided scope.
pub(super) fn scopes_of(observation: &Value) -> Vec<&Value> {
    match observation["scopes"].as_array() {
        Some(scopes) => scopes.iter().collect(),
        None => vec![observation],
    }
}
/// A provider credit balance as observed: a finite JSON number, or a plain decimal
/// string (digits with an optional fraction and an optional leading minus).
/// Anything else (absent, null, empty, `NaN`, `inf`, exponent or hex forms,
/// other types) is not a valid observation and yields `None`, never a number.
fn credit_balance(balance: &Value) -> Option<f64> {
    let parsed = match balance {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let digits = s.trim().strip_prefix('-').unwrap_or_else(|| s.trim());
            let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
            let plain = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
            (plain(whole) && plain(fraction)).then(|| s.trim().parse().ok())?
        }
        _ => None,
    };
    parsed.filter(|b| b.is_finite())
}
/// What one provider observation says about purchased credits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum CreditKind {
    /// The provider reports `unlimited` (consistent with `has_credits`): its own
    /// authoritative signal that usage past the plan is not capped by a balance.
    Unlimited,
    /// `has_credits` with a finite positive balance: purchased credits that remain.
    /// The amount itself is not retained; while the balance is positive these credits
    /// lift the plan's 100% limit (see [`Credits::covers_unbounded`]).
    Balance,
    /// The provider reports no credits (`has_credits` false, no positive balance).
    None,
}
/// A typed credit observation. It carries no time: a rollout line's timestamp is
/// when the line was written, not proof of when the provider observed its credits,
/// so credits decide usage-based eligibility only and never lift a provider refusal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Credits {
    pub kind: CreditKind,
}
impl Credits {
    /// Whether these credits establish that a route can keep working past a full
    /// plan for an operation with no reliable token or cost bound (every operation
    /// Cortex routes: coordinator, worker, review and escalation turns, and the
    /// short auxiliary calls, none of which carries an enforced token cap).
    ///
    /// The provider's `unlimited` signal does, and so does a purchased balance that
    /// the provider reports as present and positive (`has_credits` with a finite
    /// balance above zero): the owner's decision is that purchased credits remove the
    /// plan's 100% limit while they remain, so such a route stays eligible. Cortex
    /// keeps no credit floor and invents no per-task amount. When the balance is spent
    /// the provider reports no credits (or the observation ages out, or is
    /// contradictory or absent), and the plan's own exhaustion applies again.
    pub fn covers_unbounded(self) -> bool {
        matches!(self.kind, CreditKind::Unlimited | CreditKind::Balance)
    }
}
/// The provider's purchased-credit observation, or `None` when there is no usable
/// signal: no credit object, non-boolean flags, or a contradictory combination
/// (`unlimited` without `has_credits`; a positive balance with `has_credits`
/// false; `has_credits` with a missing, malformed, non-finite or non-positive
/// balance). `None` never covers a route: it keeps the plan's own exhaustion.
fn credits_in(observation: &Value) -> Option<Credits> {
    let k = &observation["credits"];
    let (Some(has), Some(unlimited)) = (k["has_credits"].as_bool(), k["unlimited"].as_bool())
    else {
        return None;
    };
    let balance = credit_balance(&k["balance"]);
    let kind = match (has, unlimited) {
        (true, true) => CreditKind::Unlimited,
        (false, true) => return None,
        (false, false) => match balance {
            Some(b) if b > 0.0 => return None,
            _ => CreditKind::None,
        },
        (true, false) => match balance {
            Some(b) if b > 0.0 => CreditKind::Balance,
            _ => return None,
        },
    };
    Some(Credits { kind })
}
/// The credit state of one observation for display: `sufficient` (the provider's
/// `unlimited` signal, or a positive purchased balance: the plan's 100% limit does
/// not block the route), `none` (the provider reports no credits), or `unknown` (no
/// usable signal, see [`credits_in`]). [`credit_basis`] says which of the two
/// sufficient kinds it is.
pub(super) fn credit_state(observation: &Value) -> &'static str {
    match credits_in(observation).map(|c| c.kind) {
        Some(CreditKind::Unlimited | CreditKind::Balance) => "sufficient",
        Some(CreditKind::None) => "none",
        None => "unknown",
    }
}
/// What the credits of one observation consist of, for routing diagnostics:
/// `unlimited`, `balance` (a positive purchased balance), `none` or `unknown`.
pub(super) fn credit_basis(observation: &Value) -> &'static str {
    match credits_in(observation).map(|c| c.kind) {
        Some(CreditKind::Unlimited) => "unlimited",
        Some(CreditKind::Balance) => "balance",
        Some(CreditKind::None) => "none",
        None => "unknown",
    }
}
/// One provider observation of a route's connection as a routing decision
/// uses it. The real plan percentage and the credit coverage stay separate: a
/// covered route's percentage is still reported as observed, but it is not a
/// ranking value (see [`UsageView::ranked`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct UsageView {
    /// The highest plan usage the provider reported over every live window (`None`:
    /// not observed, never zero). It is the display value only: ranking uses
    /// [`UsageView::ranking`].
    pub raw: Option<f64>,
    /// The highest usage over the live windows that are comparable: a hot window
    /// covered by credits of its own scope is not (see `covered`), every other live
    /// window is. `None` when no window is observed or every one is covered.
    pub ranking: Option<f64>,
    /// Sufficient purchased provider credits were observed for every scope whose
    /// plan is hot and no other live window remains (`ranking` is `None`), so the
    /// plan percentage is irrelevant to whether and how well the route can work: it
    /// is neither hot nor unknown, and it is not compared. A covered scope next to
    /// an uncovered live window of another scope is not covered: that window ranks.
    pub covered: bool,
    /// At or above 100% plan usage with no sufficient credits.
    pub exhausted: bool,
    /// For display only: the window that sets `raw` (an uncovered one on a tie) is
    /// hot and its own scope's credits cover it. Unlike `covered` it does not say
    /// whether the route ranks: an uncovered window of another scope can still
    /// rank it while this window's credits explain why it does not block the route.
    pub shown_covered: bool,
    /// The credit state (see [`credit_state`]) of the scope of the window that sets
    /// `raw`, observed in the same snapshot as every other field.
    pub credits: &'static str,
    /// What those credits consist of (see [`credit_basis`]): `unlimited`, `balance`,
    /// `none` or `unknown`. Diagnostics only.
    pub credit_basis: &'static str,
}

impl UsageView {
    /// Nothing observed: for a route excluded before its provider is looked at (a
    /// typed availability hold), which is never ranked on it.
    pub(super) fn unobserved() -> Self {
        Self {
            raw: None,
            ranking: None,
            covered: false,
            exhausted: false,
            shown_covered: false,
            credits: "unknown",
            credit_basis: "unknown",
        }
    }
    /// The value a route is ranked by: the real usage, or `None` for a covered
    /// route, which carries no comparable plan usage. Callers that compare usage
    /// must treat `None` from a covered route as "not applicable" and drop the
    /// usage comparison for the whole comparison (see [`usage_comparable`]).
    pub fn ranked(self) -> Option<f64> {
        if self.covered {
            None
        } else {
            self.ranking
        }
    }
}
/// The plan-usage sort key of each route of one comparison. A covered route's
/// plan percentage is moot, and comparing it to a real percentage would let it
/// win or lose on a number its credits made irrelevant; it takes the neutral
/// usage of the routes that can be compared instead (their lower median, see
/// `auto_policy::neutral_usage`). The keys are scalars, so the order is total,
/// and the other routes keep their usage order among themselves whether or not a
/// covered one is compared with them. An unknown usage keys as zero, as before.
pub(super) fn usage_keys(views: &[UsageView]) -> Vec<f64> {
    let neutral = super::auto_policy::neutral_usage(
        views
            .iter()
            .filter(|v| !v.covered)
            .filter_map(|v| v.ranking),
    );
    views
        .iter()
        .map(|v| {
            if v.covered {
                neutral.unwrap_or(0.0)
            } else {
                v.ranking.unwrap_or(0.0)
            }
        })
        .collect()
}
fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn effort_index(e: &str) -> Option<usize> {
    EFFORTS[..5].iter().position(|v| *v == e)
}
/// An owner effort range for one tier: `{"min","max"}` from low..max, min not above max.
fn tier_range(v: &Value) -> Option<(usize, usize)> {
    let m = v.as_object()?;
    if m.len() != 2 {
        return None;
    }
    let min = effort_index(m.get("min")?.as_str()?)?;
    let max = effort_index(m.get("max")?.as_str()?)?;
    (min <= max).then_some((min, max))
}
/// The routing key naming the models a coordinator may use, apart from worker tiers.
pub(crate) const COORDINATOR_MODELS: &str = "coordinator_models";
/// `coordinator_models` is absent (or null) or a non-empty list of at most 64
/// unique `{engine, model, tiers}` entries, each placing an exact model of a
/// supported engine in at least one tier with a valid `{min, max}` effort range.
pub(crate) fn coordinator_models_valid(v: &Value) -> bool {
    if v.is_null() {
        return true;
    }
    let Some(entries) = v.as_array().filter(|a| !a.is_empty() && a.len() <= 64) else {
        return false;
    };
    let mut seen = BTreeSet::new();
    entries.iter().all(|e| {
        let Some(m) = e.as_object() else { return false };
        let engine = e["engine"].as_str();
        let model = e["model"].as_str();
        m.len() == 3
            && engine.is_some_and(|s| ["codex-acp", "claude-agent-acp", "opencode"].contains(&s))
            && model.is_some_and(|s| {
                !s.is_empty()
                    && s.chars().count() <= 256
                    && !s.chars().any(|c| c.is_whitespace() || c.is_control())
            })
            && seen.insert((engine, model))
            && e["tiers"].as_object().is_some_and(|t| {
                !t.is_empty()
                    && t.iter()
                        .all(|(k, r)| TIERS.contains(&k.as_str()) && tier_range(r).is_some())
            })
    })
}
/// `tier_efforts` is absent or a non-empty map of placed tiers to valid ranges.
pub(crate) fn tier_efforts_valid(v: &Value, placed: &[&str]) -> bool {
    if v.is_null() {
        return true;
    }
    v.as_object().is_some_and(|m| {
        !m.is_empty()
            && m.iter()
                .all(|(t, r)| placed.contains(&t.as_str()) && tier_range(r).is_some())
    })
}
pub(super) fn validate_policy(r: &Value) -> CoreResult<()> {
    if !coordinator_models_valid(&r[COORDINATOR_MODELS]) {
        return refuse("invalid_routing_overrides");
    }
    if let Some(engines) = r["models"].as_object() {
        for engine in engines.values() {
            if let Some(policy) = engine.get("policy").filter(|v| !v.is_null()) {
                let entries = policy
                    .as_object()
                    .ok_or(CoreError::Refused("invalid_routing_overrides"))?;
                for (model, p) in entries {
                    let attrs = p
                        .as_object()
                        .ok_or(CoreError::Refused("invalid_routing_overrides"))?;
                    if !tier_efforts_valid(&p["tier_efforts"], &tiers(&engine["tiers"][model])) {
                        return refuse("invalid_routing_overrides");
                    }
                    if attrs.keys().any(|k| {
                        ![
                            "effort_floor",
                            "max_effort",
                            "effort_ladder",
                            "tier_efforts",
                            "also_standard_for",
                            "preferred_for",
                            "preferred_when",
                            "request_names",
                        ]
                        .contains(&k.as_str())
                    }) {
                        return refuse("invalid_routing_overrides");
                    }
                    for key in ["effort_floor", "max_effort"] {
                        if !p[key].is_null()
                            && !p[key].as_str().is_some_and(|s| EFFORTS[..5].contains(&s))
                        {
                            return refuse("invalid_routing_overrides");
                        }
                    }
                    for key in [
                        "preferred_for",
                        "also_standard_for",
                        "effort_ladder",
                        "request_names",
                    ] {
                        if p[key].is_null() {
                            continue;
                        }
                        let a = super::strings(&p[key])?;
                        if a.len() > 1000 || a.iter().collect::<BTreeSet<_>>().len() != a.len() {
                            return refuse("invalid_routing_overrides");
                        }
                        if ["preferred_for", "also_standard_for"].contains(&key)
                            && a.iter()
                                .any(|s| s != "implementation" && !KINDS.contains(&s.as_str()))
                        {
                            return refuse("invalid_routing_overrides");
                        }
                        if key == "effort_ladder"
                            && (a.iter().any(|s| !EFFORTS[..5].contains(&s.as_str()))
                                || a.windows(2).any(|w| {
                                    EFFORTS.iter().position(|s| *s == w[0])
                                        >= EFFORTS.iter().position(|s| *s == w[1])
                                }))
                        {
                            return refuse("invalid_routing_overrides");
                        }
                        if key == "request_names"
                            && (a.len() > 16
                                || a.iter().any(|s| {
                                    s.chars().count() < 2
                                        || s.chars().count() > 32
                                        || !s
                                            .chars()
                                            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
                                }))
                        {
                            return refuse("invalid_routing_overrides");
                        }
                    }
                    if !p["preferred_when"].is_null()
                        && !p["preferred_when"].as_str().is_some_and(|s| {
                            !s.trim().is_empty()
                                && s.chars().count() <= 500
                                && !s.chars().any(char::is_control)
                        })
                    {
                        return refuse("invalid_routing_overrides");
                    }
                    if let (Some(f), Some(m)) =
                        (p["effort_floor"].as_str(), p["max_effort"].as_str())
                    {
                        if EFFORTS.iter().position(|s| *s == f)
                            > EFFORTS.iter().position(|s| *s == m)
                        {
                            return refuse("invalid_routing_overrides");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
impl RouteResolver {
    fn config(&self, c: &Candidate) -> &Value {
        &self.rules["models"][c.engine()]
    }
    fn policy(&self, c: &Candidate) -> &Value {
        &self.config(c)["policy"][c.model()]
    }
    pub(super) fn placed(&self, c: &Candidate) -> Vec<&str> {
        tiers(&self.config(c)["tiers"][c.model()])
    }
    pub(super) fn automatic(&self, c: &Candidate) -> Option<&'static str> {
        if !contains(&self.config(c)["auto"], c.model()) {
            Some("not_selected")
        } else if self.placed(c).is_empty() {
            Some("policy_missing")
        } else {
            None
        }
    }
    fn affinity(&self, kind: &str) -> (Option<&str>, bool) {
        let a = &self.rules["engine_affinity"];
        let configured = a
            .get(kind)
            .or_else(|| {
                if kind.starts_with("implementation_") {
                    a.get("implementation")
                } else {
                    None
                }
            })
            .or_else(|| a.get("*"));
        if let Some(value) = configured {
            return (value.as_str(), true);
        }
        (
            match kind {
                "implementation_backend" | "implementation_frontend" | "operations" => {
                    Some("codex-acp")
                }
                "debugging" | "testing" => None,
                _ => Some("claude-agent-acp"),
            },
            false,
        )
    }
    fn effort_tier<'a>(&self, c: &Candidate, tier: &'a str) -> &'a str {
        // A light-only model can also serve standard work. Its configured
        // light range still bounds effort for that assignment.
        if tier == "standard" {
            let placed = self.placed(c);
            if !placed.contains(&"standard") && placed.contains(&"light") {
                return "light";
            }
        }
        tier
    }

    fn permitted(&self, c: &Candidate, tier: &str) -> CoreResult<Vec<String>> {
        let tier = self.effort_tier(c, tier);
        let p = self.policy(c);
        let offered: BTreeSet<_> = c.entry["route"]["supported_parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p[0] == "thought_level")
            .filter_map(|p| p[1].as_str())
            .collect();
        // An owner range for this tier replaces the floor, maximum and the
        // light-only `max` rule; both of its bounds must be offered by the route.
        if let Some((min, max)) = tier_range(&p["tier_efforts"][tier]) {
            if !offered.contains(EFFORTS[min]) || !offered.contains(EFFORTS[max]) {
                return refuse("model_effort_policy_unsupported");
            }
            return Ok(EFFORTS[min..=max]
                .iter()
                .filter(|e| offered.contains(**e))
                .map(|e| e.to_string())
                .collect());
        }
        let floor = p["effort_floor"].as_str();
        let ladder: Vec<_> = p["effort_ladder"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if floor.is_some_and(|f| !offered.contains(f))
            || ladder.iter().any(|e| !offered.contains(e))
        {
            return refuse("model_effort_policy_unsupported");
        }
        let max = p["max_effort"].as_str().or(if tier == "flagship" {
            Some("high")
        } else {
            None
        });
        let mut result = Vec::new();
        for (i, e) in EFFORTS.iter().enumerate() {
            if offered.contains(e)
                && *e != "ultra"
                && (tier == "light" || *e != "max" || ladder.contains(e))
                && max.is_none_or(|m| i <= EFFORTS.iter().position(|v| *v == m).unwrap_or(0))
                && floor.is_none_or(|f| i >= EFFORTS.iter().position(|v| *v == f).unwrap_or(6))
            {
                result.push(e.to_string());
            }
        }
        if result.is_empty()
            && (floor.is_some()
                || max.is_some() && !p["max_effort"].is_null()
                || !ladder.is_empty())
        {
            return refuse("model_effort_policy_unsupported");
        }
        Ok(result)
    }
    fn efforts_any(&self, c: &Candidate) -> CoreResult<Vec<String>> {
        let mut result = BTreeSet::new();
        for tier in self.placed(c) {
            result.extend(self.permitted(c, tier)?);
        }
        Ok(EFFORTS
            .iter()
            .filter(|e| result.contains(**e))
            .map(|s| s.to_string())
            .collect())
    }
    /// Connections advertising the same model can offer different efforts.
    /// Only accounts that can honour the exact request compete on usage.
    fn named_connection<'a>(
        &self,
        candidates: impl Iterator<Item = &'a Candidate>,
        effort: Option<&str>,
        route_error: &'static str,
        effort_error: &'static str,
    ) -> CoreResult<&'a Candidate> {
        let mut matches = Vec::new();
        let mut unsupported = None;
        for c in candidates {
            let view = self.usage_view(c)?;
            if view.exhausted {
                continue;
            }
            if let Some(level) = effort {
                match self.efforts_any(c) {
                    Ok(levels) if levels.iter().any(|e| e == level) => {}
                    Ok(_) => {
                        unsupported = Some(CoreError::Refused(effort_error));
                        continue;
                    }
                    Err(error) => {
                        unsupported.get_or_insert(error);
                        continue;
                    }
                }
            }
            matches.push((c, view));
        }
        let keys = usage_keys(&matches.iter().map(|(_, v)| *v).collect::<Vec<_>>());
        matches
            .into_iter()
            .zip(keys)
            .min_by(|a, b| {
                hot(a.0 .1.ranked())
                    .cmp(&hot(b.0 .1.ranked()))
                    .then_with(|| a.1.total_cmp(&b.1))
            })
            .map(|((c, _), _)| c)
            .ok_or_else(|| unsupported.unwrap_or(CoreError::Refused(route_error)))
    }

    /// The owner's explicit coordinator list (`coordinator_models`), when the
    /// profile has one. Without it, the coordinator falls back to the worker
    /// tiers (the legacy coupling of profiles written before the list).
    fn coordinator_list(&self) -> Option<&Vec<Value>> {
        self.rules[COORDINATOR_MODELS].as_array()
    }
    /// This route's entry in the coordinator list.
    fn coordinator_entry(&self, c: &Candidate) -> Option<&Value> {
        self.coordinator_list()?
            .iter()
            .find(|e| e["engine"] == c.engine() && e["model"] == c.model())
    }
    /// The tiers this route may coordinate at: its coordinator-list tiers, or
    /// (legacy profile without the list) its worker tiers.
    fn coordinator_placed(&self, c: &Candidate) -> Vec<&'static str> {
        if self.coordinator_list().is_some() {
            let tiers = self.coordinator_entry(c).map(|e| &e["tiers"]);
            return TIERS
                .into_iter()
                .filter(|t| tiers.is_some_and(|m| m.get(*t).is_some()))
                .collect();
        }
        TIERS
            .into_iter()
            .filter(|t| self.placed(c).contains(t))
            .collect()
    }
    /// The offered efforts of one coordinator tier: inside the list's range for
    /// it (both bounds must be offered by the route), or the worker policy of
    /// that tier for a legacy profile.
    fn coordinator_permitted(&self, c: &Candidate, tier: &str) -> CoreResult<Vec<String>> {
        if self.coordinator_list().is_none() {
            return self.permitted(c, tier);
        }
        let range = self
            .coordinator_entry(c)
            .and_then(|e| tier_range(&e["tiers"][tier]))
            .ok_or(CoreError::Refused("model_effort_policy_unsupported"))?;
        let offered: BTreeSet<_> = c.entry["route"]["supported_parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p[0] == "thought_level")
            .filter_map(|p| p[1].as_str())
            .collect();
        let (min, max) = range;
        if !offered.contains(EFFORTS[min]) || !offered.contains(EFFORTS[max]) {
            return refuse("model_effort_policy_unsupported");
        }
        Ok(EFFORTS[min..=max]
            .iter()
            .filter(|e| offered.contains(**e))
            .map(|e| e.to_string())
            .collect())
    }
    /// The profile names its coordinator models: explicitly with a coordinator
    /// list, or (legacy) once any engine places a model in a worker tier.
    pub(super) fn profile_constrained(&self) -> bool {
        self.coordinator_list().is_some()
            || self.rules["models"].as_object().is_some_and(|engines| {
                engines.values().any(|e| {
                    e["tiers"]
                        .as_object()
                        .is_some_and(|m| m.values().any(|t| !tiers(t).is_empty()))
                })
            })
    }
    /// The efforts a coordinator on this route may use: the union of the
    /// model's coordinator ranges (tiers whose range the route cannot honour
    /// add nothing). `None` when the profile names no coordinator models at
    /// all, or when this listed model's route offers no effort setting (no
    /// effort to constrain); an empty list when this model is outside the
    /// coordinator list or none of its ranges can be honoured.
    pub(super) fn coordinator_efforts(&self, c: &Candidate) -> Option<Vec<String>> {
        if !self.profile_constrained() {
            return None;
        }
        let mut result = BTreeSet::new();
        let placed = self.coordinator_placed(c);
        let mut honoured = false;
        for tier in &placed {
            if let Ok(efforts) = self.coordinator_permitted(c, tier) {
                honoured = true;
                result.extend(efforts);
            }
        }
        let offers_effort = c.entry["route"]["supported_parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| p[0] == "thought_level");
        if !offers_effort && !placed.is_empty() && (honoured || self.coordinator_list().is_some()) {
            return None;
        }
        Some(
            EFFORTS
                .iter()
                .filter(|e| result.contains(**e))
                .map(|s| s.to_string())
                .collect(),
        )
    }
    /// Whether this route may coordinate under the profile.
    pub(super) fn coordinator_eligible(&self, c: &Candidate) -> bool {
        self.coordinator_efforts(c).is_none_or(|e| !e.is_empty())
    }
    /// The automatic coordinator route of one task: the cheapest `(model, effort)`
    /// pair, among the owner's coordinator models, whose capability covers the
    /// assessed difficulty (`auto_policy`). Models come from the coordinator
    /// list, or from the worker tiers for a legacy profile without one. An
    /// exhausted provider is skipped and a hot one goes last. `None` when no
    /// model is usable.
    pub(crate) fn coordinator_route(&self, ask: &CoordinatorAsk) -> CoreResult<Option<Value>> {
        self.deciding(|| self.coordinator_route_snapshot(ask))
    }
    fn coordinator_route_snapshot(&self, ask: &CoordinatorAsk) -> CoreResult<Option<Value>> {
        use super::auto_policy as auto;
        let target = auto::target(ask.classification, ask.strategy, ask.adaptive);
        let CoordinatorPairs { pairs, choices, .. } =
            self.coordinator_pairs(&ask.classification.intent, ask.holds)?;
        let Some(selection) = auto::select(
            &choices,
            &target,
            ask.strategy,
            auto::Constraints {
                flagship_requested: ask.flagship_requested,
                ..Default::default()
            },
        ) else {
            return Ok(None);
        };
        let (c, effort) = pairs[selection.index];
        let choice = &choices[selection.index];
        let chosen = auto::Chosen {
            engine: c.engine(),
            model: c.model(),
            effort,
            class: choice.class,
            used_percent: choice.shown_percent(),
            credit_covered: choice.shown_covered,
        };
        let resolution = auto::resolution(
            ask.source,
            ask.strategy,
            ask.adaptive,
            ask.classification,
            &target,
            Some((&selection, &chosen)),
        );
        Ok(Some(json!({"routeId":c.route_id(),"engine":c.engine(),
            "model":c.model(),"connectionId":c.connection_id(),"tier":target.tier_name(),
            "effort":effort,"usedPercent":choice.shown_percent(),"creditCovered":choice.shown_covered,
            "resolution":resolution})))
    }
    /// Every selectable `(model, effort)` pair of the coordinator pool, already
    /// filtered by the hard rules (owner allow-list, effort ranges, exhausted
    /// providers). `blocked` holds the pairs of exhausted providers, which no
    /// decision may choose but which explain a refusal.
    ///
    /// `holds` are the retained availability holds (`ROUTE_UNAVAILABLE`) of the
    /// decision: a route one of them still applies to is blocked exactly as the
    /// worker path blocks it (`blocked`), so no decision picks it. `None` is used
    /// only where no task evidence exists yet (the first resolution).
    pub(super) fn coordinator_pairs(
        &self,
        intent: &str,
        holds: Option<&Evidence>,
    ) -> CoreResult<CoordinatorPairs<'_>> {
        use super::auto_policy as auto;
        let costs = super::cost::table(&self.environment.state);
        let mut pairs: Vec<(&Candidate, Option<&'static str>)> = Vec::new();
        let mut choices: Vec<auto::Choice> = Vec::new();
        let mut blocked: Vec<auto::Choice> = Vec::new();
        // The owner's unlimited/limited plan-pace balance, one class per pool route.
        let pace_class: BTreeMap<String, u8> = {
            let pool: Vec<&Candidate> = self
                .candidates
                .iter()
                .filter(|c| {
                    self.allowed(c, false) && self.window_open(c) && !c.route_id().is_empty()
                })
                .collect();
            pool.iter()
                .zip(self.pace_classes(&pool))
                .map(|(c, class)| (c.route_id().to_owned(), class))
                .collect()
        };
        for (index, c) in self.candidates.iter().enumerate().filter(|(_, c)| {
            self.allowed(c, false) && self.window_open(c) && !c.route_id().is_empty()
        }) {
            let placed = self.coordinator_placed(c);
            let mut placements: Vec<(usize, Vec<usize>)> = Vec::new();
            for tier in &placed {
                let (Some(t), Ok(efforts)) =
                    (auto::tier_index(tier), self.coordinator_permitted(c, tier))
                else {
                    continue;
                };
                placements.push((
                    t,
                    efforts
                        .iter()
                        .filter_map(|e| auto::effort_index(e))
                        .collect(),
                ));
            }
            let offers_effort = c.entry["route"]["supported_parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|p| p[0] == "thought_level");
            // A route the coordinator profile places nowhere is no pair of this pool: its
            // provider is not read.
            if placed.is_empty()
                || (offers_effort && placements.iter().all(|(_, efforts)| efforts.is_empty()))
            {
                continue;
            }
            // A typed availability hold excludes the route before any usage is read: a
            // held pair is only kept (as blocked) to explain a refusal, and neither its
            // usage nor its credits can change that.
            let held = holds.is_some_and(|e| self.blocked(c, e).is_some());
            let view = if held {
                UsageView::unobserved()
            } else {
                self.usage_view(c)?
            };
            let position = self
                .coordinator_list()
                .and_then(|list| {
                    list.iter()
                        .position(|e| e["engine"] == c.engine() && e["model"] == c.model())
                })
                .unwrap_or(index);
            let mut push = |class: usize, effort: usize, name: Option<&'static str>| {
                let choice = auto::Choice {
                    group: index,
                    class,
                    effort,
                    used: view.ranking,
                    shown: view.raw,
                    covered: view.covered,
                    shown_covered: view.shown_covered,
                    position,
                    cost: name.and_then(|e| costs.cost(c.engine(), c.model(), e)),
                    history: self.history.stat(
                        "coordinator",
                        intent,
                        c.engine(),
                        c.model(),
                        name.unwrap_or("default"),
                    ),
                    pace: pace_class.get(c.route_id()).copied().unwrap_or(0),
                };
                if view.exhausted || held {
                    blocked.push(choice);
                } else {
                    choices.push(choice);
                    pairs.push((c, name));
                }
            };
            if offers_effort {
                let all: BTreeSet<usize> = placements.iter().flat_map(|(_, e)| e.clone()).collect();
                for effort in all {
                    if let Some(class) = auto::class_of(&placements, effort) {
                        push(class, effort, Some(auto::EFFORTS[effort]));
                    }
                }
            } else if let Some(class) = placed.iter().filter_map(|t| auto::tier_index(t)).max() {
                // No effort selector: the pair runs at its highest placed tier's natural effort.
                push(class, auto::natural_effort(class), None);
            }
        }
        Ok(CoordinatorPairs {
            pairs,
            choices,
            blocked,
        })
    }
    /// The automatic route of one sprint task: its declared complexity (low,
    /// normal, high) is a synthetic classification (Light, Standard, Deep) for
    /// the shared `coordinator_route`. High work starts at Deep, not on a
    /// flagship; escalation is armed.
    ///
    /// With no listed model at all (no automatic pool) the answer is `None` and the
    /// task keeps the owner's default coordinator. With a pool in which nothing covers
    /// the complexity right now (weaker models only, or every provider exhausted) the
    /// answer is `{"unmet": true, "complexity"}`: the task is still an automatic
    /// member, routed again at dispatch on the holds then in force, and it never
    /// starts on a weaker or unpriced default instead.
    pub fn sprint_route(&self, complexity: &str) -> CoreResult<Option<Value>> {
        self.deciding(|| {
            if let Some(route) = self.sprint_route_held(complexity, None)? {
                return Ok(Some(route));
            }
            let intent = super::auto_policy::Classification::declared(complexity).intent;
            let pool = self.coordinator_pairs(&intent, None)?;
            Ok((!pool.pairs.is_empty() || !pool.blocked.is_empty())
                .then(|| json!({"unmet":true,"complexity":complexity})))
        })
    }
    /// [`Self::sprint_route`] decided on the retained availability holds `holds`
    /// (`ROUTE_UNAVAILABLE` events): a route one of them applies to is never chosen,
    /// and the declared complexity stays the capability floor, so a held route is
    /// replaced by the cheapest route that still covers it (or by none), never by a
    /// weaker one.
    pub fn sprint_route_held(
        &self,
        complexity: &str,
        holds: Option<&Evidence>,
    ) -> CoreResult<Option<Value>> {
        let classification = super::auto_policy::Classification::declared(complexity);
        let route = self.coordinator_route(&CoordinatorAsk {
            classification: &classification,
            strategy: super::auto_policy::Strategy::Balanced,
            adaptive: true,
            flagship_requested: false,
            source: "sprint",
            holds,
        })?;
        // A route that does not cover the declared complexity is no route (the
        // strongest pair that exists is not an answer for the member).
        Ok(route
            .filter(|r| r["resolution"]["selection"]["covers"] == true)
            .map(|mut r| {
                r["complexity"] = json!(complexity);
                r
            }))
    }
    /// Run one routing decision as one selection pass over the provider evidence.
    ///
    /// A decision never waits for a provider and never reads one: it ranks what the
    /// cache holds (evidence past its lifetime is unknown, so it covers nothing and
    /// the existing exhaustion behavior applies; the background pass in
    /// `credit_renewal` is the only thing that renews it). Within the pass every
    /// connection is observed once, whatever number of its models are ranked, and
    /// every window and credit is judged on the pass's one clock, so two models of one
    /// account can never be ranked on different generations of its evidence. A
    /// decision nested in another one (a sprint route, a preview) belongs to the
    /// outer pass.
    ///
    /// Loaders and projections that do not come through here read the cache as they
    /// find it, on the system clock.
    pub(super) fn deciding<T>(&self, run: impl FnOnce() -> CoreResult<T>) -> CoreResult<T> {
        if PASS.with(|pass| pass.borrow().is_some()) {
            return run();
        }
        PASS.with(|pass| {
            *pass.borrow_mut() = Some(Pass {
                now: now(),
                observed: Default::default(),
            });
        });
        let _scope = PassScope;
        run()
    }
    /// One provider observation of a route's connection, read once for a decision:
    /// the plan usage and whether the route is exhausted (at or above 100% usage
    /// with no provider credits available; credits that are available are spent
    /// instead of blocking). Credits come from the same observation as the usage,
    /// so a decision never reads the provider state twice.
    pub(super) fn usage_view(&self, c: &Candidate) -> CoreResult<UsageView> {
        let cached = self.cached_windows(c)?;
        Ok(self.assess(c, &cached))
    }
    /// The usage decision over every live window of one observation, and the
    /// credit state to display with it.
    ///
    /// Exhaustion is judged per window, never per selected scope. A window is
    /// dropped on its own only when it is expired or invalid (see
    /// [`Self::live_windows`]); dropping one never erases another. Every window
    /// that remains is judged against the credits observed for its own limit scope
    /// only: provider credits that remain (the provider's `unlimited` signal or
    /// a positive purchased balance, see [`Credits::covers_unbounded`]) make that
    /// scope's hot percentage irrelevant (neither excluded, demoted nor ranked at
    /// an invented value), while absent, unknown, contradictory or empty (spent)
    /// credits, and credits of any other scope, keep the real exhaustion.
    /// A route is `covered` only when every hot window is covered; it is
    /// exhausted when any window at or above 100% is not. The raw maximum is the
    /// display value; the ranking value is the maximum over the windows that are
    /// not covered hot ones, so a covered 100% never ranks a route while an
    /// uncovered percentage of another applicable scope still does.
    fn assess(&self, c: &Candidate, cached: &Value) -> UsageView {
        let codex = c.engine() == "codex-acp";
        let (mut raw, mut ranking): (Option<f64>, Option<f64>) = (None, None);
        let (mut any_hot, mut all_hot_covered, mut exhausted) = (false, true, false);
        // The window shown with its credit state: the hottest (the displayed
        // percentage), an uncovered one first on a tie.
        let mut shown: Option<(f64, bool, &'static str, &'static str, bool)> = None;
        for scope in scopes_of(cached) {
            let covers = codex && credits_in(scope).is_some_and(Credits::covers_unbounded);
            let live = self.live_windows(c, scope);
            // A scope whose hot plan its own credits cover is moot as a whole: none of
            // its percentages is a ranking value. Every other live window is, wherever
            // its scope is.
            let moot = covers && live.iter().any(|u| hot(Some(*u)));
            for used in live {
                raw = Some(raw.map_or(used, |old| old.max(used)));
                if hot(Some(used)) {
                    any_hot = true;
                    all_hot_covered &= covers;
                }
                if !moot {
                    ranking = Some(ranking.map_or(used, |old| old.max(used)));
                }
                exhausted |= used >= 100.0 && !covers;
                let (state, basis) = if codex {
                    (credit_state(scope), credit_basis(scope))
                } else {
                    ("unknown", "unknown")
                };
                if shown.is_none_or(|(most, uncovered, ..)| (used, !covers) > (most, uncovered)) {
                    shown = Some((used, !covers, state, basis, covers && hot(Some(used))));
                }
            }
        }
        let (credits, credit_basis, shown_covered) = shown.map_or_else(
            || {
                if codex {
                    (credit_state(cached), self::credit_basis(cached), false)
                } else {
                    ("unknown", "unknown", false)
                }
            },
            |(_, _, state, basis, covered)| (state, basis, covered),
        );
        UsageView {
            raw,
            ranking,
            covered: any_hot && all_hot_covered && ranking.is_none(),
            exhausted,
            shown_covered,
            credits,
            credit_basis,
        }
    }
    /// The ranking usage (`None` when unknown or covered, see [`UsageView::ranked`])
    /// and whether the route is exhausted. Use [`Self::usage_view`] where a covered
    /// route must be told from an unknown one.
    pub(super) fn usage_state(&self, c: &Candidate) -> CoreResult<(Option<f64>, bool)> {
        let view = self.usage_view(c)?;
        Ok((view.ranked(), view.exhausted))
    }
    /// The observation of one connection: the pass's own when this pass already read
    /// it, else the cache read now (and kept for the rest of the pass).
    pub(super) fn cached_windows(&self, c: &Candidate) -> CoreResult<Value> {
        if c.engine() == "opencode" {
            // One OpenCode connection can serve different providers and accounts.
            // Never use connection-wide observations or attach one provider's window
            // to another provider's exact model identity.
            let Some((id, _)) = c.model().split_once('/') else {
                return Ok(json!({}));
            };
            let key = format!("{}:{id}", c.connection_id());
            if let Some(seen) = pass_observation(&key) {
                return Ok(seen);
            }
            let windows = crate::machine::openkodo_usage::providers(&self.environment.home)
                .into_iter()
                .find(|p| p.id == id)
                .map_or_else(
                    || json!({}),
                    |p| p.windows(&self.environment.state, pass_now()),
                );
            pass_remember(&key, &windows);
            return Ok(windows);
        }
        if let Some(seen) = pass_observation(c.connection_id()) {
            return Ok(seen);
        }
        let fresh = self.read_observation(c)?;
        pass_remember(c.connection_id(), &fresh);
        Ok(fresh)
    }
    fn read_observation(&self, c: &Candidate) -> CoreResult<Value> {
        if let Some(snapshot) = super::injected_quota(c.connection_id()) {
            return Ok(snapshot);
        }
        let cache = read(
            &self
                .environment
                .state
                .join("cortex/quota")
                .join(format!("{}.json", c.connection_id())),
            true,
        )?
        .unwrap_or(json!({}));
        let cached = if c.engine() == "codex-acp" {
            c.connection["credential_ref"]["path"]
                .as_str()
                .map(std::path::Path::new)
                .map(|home| {
                    super::codex_quota_at(
                        &self.environment,
                        c.connection_id(),
                        home,
                        &cache,
                        pass_now(),
                    )
                })
                .unwrap_or(json!({}))
        } else {
            cache
        };
        Ok(cached)
    }
    pub(super) fn usage(&self, c: &Candidate) -> CoreResult<Option<f64>> {
        Ok(self.usage_state(c)?.0)
    }
    /// The usable plan percentages of one limit scope's windows: a window is
    /// dropped on its own when it is expired, out of range or not of this route.
    fn live_windows(&self, c: &Candidate, windows: &Value) -> Vec<f64> {
        let mut live = Vec::new();
        if let Some(windows) = windows.as_object() {
            for (name, w) in windows {
                if name.contains("overage")
                    || c.engine() == "claude-agent-acp" && name == "five_hour"
                {
                    continue;
                }
                if w["resets_at"].as_f64().is_some_and(|t| t <= pass_now()) {
                    continue;
                }
                let association = self.rules["quota_windows"][c.engine()]
                    .as_array()
                    .and_then(|a| a.iter().find(|v| v["window"] == *name))
                    .map(|v| &v["models"]);
                if association.is_some_and(|a| a.is_array() && !contains(a, c.model())) {
                    continue;
                }
                if let Some(n) = w["used"]
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 100.0)
                {
                    live.push(n);
                }
            }
        }
        live
    }
    /// The one availability-hold decision shared by the route menu and every
    /// automatic route choice: the newest unexpired hold that still applies to this
    /// exact route, or `None` when the route is free of holds.
    ///
    /// `evidence.unavailable` carries every unexpired event newest first, so all of
    /// them are evaluated. A quota-limit event is a typed provider refusal, not a
    /// usage percentage, so provider credits never skip it: a rollout line proves
    /// neither that the provider observed its credits after the refusal nor for
    /// which scope (the pinned Codex client can copy earlier credits into a newer
    /// snapshot). It ends by expiry and the existing probe. Usage-based eligibility
    /// is separate ([`Self::usage_view`]). A hold of another connection, or of
    /// another model, never applies here.
    pub(super) fn blocked<'a>(&self, c: &Candidate, evidence: &'a Evidence) -> Option<&'a Value> {
        evidence.unavailable.iter().find(|v| {
            if v["connection_id"] != c.connection_id()
                || (!v["model"].is_null() && v["model"] != c.model())
            {
                return false;
            }
            // A successful native login recheck records an observed timestamp on
            // the exact connection. It clears only an older auth hold, never a
            // generic provider outage or an event without a bound observation.
            if v["reason"] == "engine_authentication_required" {
                let checked = c.connection["auth_observed_at_ms"].as_i64();
                let observed = v["observed_at_ms"].as_i64();
                return checked
                    .zip(observed)
                    .is_none_or(|(checked, observed)| checked <= observed);
            }
            true
        })
    }
    fn attrs(&self, c: &Candidate) -> Value {
        let p = self.policy(c);
        let mut sources = json!({});
        for key in [
            "effort_floor",
            "max_effort",
            "effort_ladder",
            "tier_efforts",
            "also_standard_for",
            "preferred_for",
            "preferred_when",
            "request_names",
        ] {
            if !p[key].is_null() {
                sources[key] = json!("configured");
            }
        }
        let mut attrs = json!({"effort_floor":p["effort_floor"],"max_effort":p["max_effort"],
            "effort_ladder":p["effort_ladder"].as_array().cloned().unwrap_or_default(),
            "also_standard_for":kinds(&p["also_standard_for"]),"preferred_for":kinds(&p["preferred_for"]),
            "preferred_when":p["preferred_when"],"request_names":p["request_names"].as_array().cloned().unwrap_or_default(),
            "attribute_sources":sources});
        if !p["tier_efforts"].is_null() {
            attrs["tier_efforts"] = p["tier_efforts"].clone();
        }
        attrs
    }
    pub fn previews(&self, plan: &Value, evidence: &Evidence) -> CoreResult<Value> {
        self.deciding(|| self.previews_snapshot(plan, evidence))
    }
    fn previews_snapshot(&self, plan: &Value, evidence: &Evidence) -> CoreResult<Value> {
        let mut result = Vec::new();
        for n in plan["tasks"]
            .as_array()
            .ok_or(CoreError::Refused("invalid_plan"))?
        {
            let role = n["role"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_plan"))?;
            let role = if role.starts_with("worker-") {
                role.into()
            } else {
                format!("worker-{role}")
            };
            let hint = n["model"].as_str().unwrap_or("auto");
            let kind = effective_kind(&self.rules, &role, n);
            if hint.contains('/')
                && !self.candidates.iter().any(|c| {
                    label(c) == hint && self.allowed(c, true) && !self.placed(c).is_empty()
                })
            {
                return refuse("unknown_model_hint");
            }
            let (grant, changed, _) = self.consent(&role, kind, hint, evidence);
            let tier = TIERS[node_tier(
                n,
                &role,
                n["complexity"].as_str().unwrap_or("normal"),
                false,
            )];
            let mut item = json!({"node":n["id"],"model":hint,"tier_now":tier,"work_kind":kind,
                "preview_status":if hint=="auto"{"auto"}else{"pending_dispatch"}});
            if let Some(change) = changed {
                item["project_instruction_note"] = json!(format!(
                    "{} changed after this task started, so its model requirement for this role's work does not apply to this task; it applies from the next task.",
                    change["path"].as_str().unwrap_or("")
                ));
                item["project_instruction"] = change;
            }
            if let Some(grant) = grant {
                if grant["source"] == "project_instruction" {
                    item["preview_status"] = json!("pending_dispatch:project_instruction");
                    item["project_instruction"] = json!({"route":grant["family"],"path":grant["path"],"line":grant["line"],"matched":grant["matched"]});
                    if hint != grant["family"].as_str().unwrap_or("") {
                        item["preview_note"] = json!(
                            "The project's own instruction file requires this route for this role's work. It counts as the owner's request: dispatch uses it instead of this hint, ahead of pins, owner preferred models and usage, and refuses visibly rather than substituting when it cannot run."
                        );
                    }
                } else {
                    item["preview_status"] = json!("pending_dispatch:user_request");
                    item["user_request"] = grant["source_ref"].clone();
                }
            } else if hint.contains('/') {
                let mut context = WorkerRouteContext::default();
                let chosen = match self.choose_with_context(
                    &role,
                    n,
                    evidence,
                    false,
                    None,
                    &mut context,
                ) {
                    Ok(chosen) => chosen,
                    Err(e)
                        if e.code()
                            == cortex_core::lifecycle::automatic::NO_MODEL_LISTED_FOR_WORK_KIND =>
                    {
                        item["preview_status"] = json!(e.code());
                        item["preview_note"] = context.block["message"].clone();
                        result.push(item);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                item["preview_status"] = chosen.decision["model_hint_status"].clone();
                if item["preview_status"] == "honoured" {
                    item["preview_status"] = json!("pending_dispatch");
                }
                if item["preview_status"] == "ignored:off_kind" {
                    item["preview_note"] = json!(
                        "The hinted model is not listed for this kind of work. Dispatch will rank the eligible listed models."
                    );
                }
                if item["preview_status"] == "ignored:owner_preferred" {
                    let mut preferred = chosen.decision["purpose"]["preferred"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    preferred.sort_by_key(Value::to_string);
                    item["owner_preferred"] = json!(preferred);
                    item["preview_note"] = json!(
                        "The owner's preferred models for this work outrank this hint, so dispatch will choose one of owner_preferred; that is a legitimate route, not a mismatch to block on. Only a recorded user request for this exact route changes it."
                    );
                }
            }
            result.push(item);
        }
        Ok(json!(result))
    }
    pub fn menu(&self, evidence: &Evidence) -> CoreResult<Value> {
        self.deciding(|| self.menu_snapshot(evidence))
    }
    fn menu_snapshot(&self, evidence: &Evidence) -> CoreResult<Value> {
        let mut menu = json!({"tiers":{"flagship":[],"deep":[],"standard":[],"light":[]},"roles":{},"role_work_kinds":{},
            "quota_window_policy":{"unmapped":"conservative_shared","rules":self.rules.get("quota_windows").cloned().unwrap_or(json!({}))},
            "affinity":{},"affinity_not_eligible":{},"affinity_source":{},"preferred":{},"preferred_when":{},
            "flagship":{"routes":[],"request_names":{},"rule":"escalation, or an exact route the user explicitly asked for in this task"},"stretch":[]});
        let mut eligible = BTreeSet::new();
        for c in self
            .candidates
            .iter()
            .filter(|c| self.allowed(c, true) && self.window_open(c))
        {
            let label = label(c);
            let p = self.policy(c);
            let placed = self.placed(c);
            let reason = self.automatic(c);
            // One provider snapshot per row: eligibility, band, usage and credit
            // state all come from this assessment (a hold override stays separate).
            let view = self.usage_view(c)?;
            let exhausted = view.exhausted;
            let (credits, raw_usage) = (view.credits, view.raw);
            let blocked = self.blocked(c, evidence);
            for tier in &placed {
                let state = blocked
                    .map(|v| {
                        format!(
                            "unavailable_until:{}",
                            v["expires_at"].as_str().unwrap_or("")
                        )
                    })
                    .unwrap_or_else(|| {
                        if exhausted {
                            "exhausted".into()
                        } else {
                            "available".into()
                        }
                    });
                let band = if view.covered {
                    "covered"
                } else if view.raw.is_none() {
                    "unknown"
                } else if hot(view.ranking) {
                    "hot"
                } else {
                    "cool"
                };
                let mut quota = json!({"band":band,"used_percent":raw_usage});
                // Only an observed provider credit signal is shown; absence adds nothing.
                if credits != "unknown" {
                    quota["credits"] = json!(credits);
                }
                if credits == "sufficient" {
                    quota["credits_basis"] = json!(view.credit_basis);
                }
                menu["tiers"][*tier].as_array_mut().unwrap().push(json!({"route":label,"engine":c.engine(),"model":c.model(),
                    "connection_id":c.connection_id(),"efforts":self.permitted(c,tier)?,"state":state,
                    "auto_eligible":reason.is_none(),"auto_reason":reason.unwrap_or("eligible"),"superseded_by":null,
                    "tier_source":"configured","tiers":placed,"selection":"listed","policy":self.attrs(c),
                    "quota":quota}));
            }
            if placed.contains(&"flagship") {
                menu["flagship"]["routes"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(label));
                if p["request_names"].as_array().is_some_and(|a| !a.is_empty()) {
                    menu["flagship"]["request_names"][&label] = p["request_names"].clone();
                }
            }
            if reason.is_none() {
                eligible.insert(c.engine());
                if !p["preferred_when"].is_null() {
                    menu["preferred_when"][&label] =
                        json!({"when":p["preferred_when"],"work_kinds":kinds(&p["preferred_for"])});
                } else {
                    for kind in kinds(&p["preferred_for"]) {
                        if menu["preferred"].get(&kind).is_none() {
                            menu["preferred"][&kind] = json!([]);
                        }
                        menu["preferred"][&kind]
                            .as_array_mut()
                            .unwrap()
                            .push(json!(label));
                    }
                }
            }
            let ladder = p["effort_ladder"].as_array().cloned().unwrap_or_default();
            if placed.contains(&"light")
                && (!ladder.is_empty() || !kinds(&p["also_standard_for"]).is_empty())
            {
                let efforts = if ladder.is_empty() {
                    Value::Null
                } else {
                    json!({"light":ladder[0],"standard":ladder[1.min(ladder.len()-1)],"standard_escalated":ladder[2.min(ladder.len()-1)]})
                };
                menu["stretch"].as_array_mut().unwrap().push(json!({"route":label,"auto_eligible":reason.is_none(),
                    "effort_floor":p["effort_floor"],"efforts":efforts,"standard_work_kinds":kinds(&p["also_standard_for"]),
                    "standard_candidate_roles":ROLES.iter().map(|r|format!("worker-{r}")).filter(|r|!["worker-code-reviewer","worker-build-verification"].contains(&r.as_str())
                        && base_tier(r)>=2 && kind_in(&p["also_standard_for"],role_kind(r))).collect::<Vec<_>>(),
                    "never":"complexity high, deep or flagship work, deep roles"}));
            }
        }
        for kind in KINDS {
            let (a, configured) = self.affinity(kind);
            menu["affinity"][kind] = json!(a.filter(|a| eligible.contains(a)));
            if let Some(a) = a.filter(|a| !eligible.contains(a)) {
                menu["affinity_not_eligible"][kind] = json!(a);
            }
            menu["affinity_source"][kind] = json!(if configured {
                "routing.json"
            } else {
                "builtin"
            });
        }
        for role in cortex_core::lifecycle::plan::PLANNABLE_ROLES {
            let role = format!("worker-{role}");
            menu["role_work_kinds"][&role] = json!(role_kind(&role));
            menu["roles"][&role] = json!({"low":TIERS[node_tier(&Value::Null,&role,"low",false)],"normal":TIERS[node_tier(&Value::Null,&role,"normal",false)],"high":TIERS[node_tier(&Value::Null,&role,"high",false)]});
        }
        Ok(menu)
    }
    fn resolved(
        &self,
        c: &Candidate,
        tier: &str,
        effort: Option<&str>,
        basis: &'static str,
        mut decision: Value,
        escalated: bool,
        kind: &str,
    ) -> CoreResult<SelectedRoute> {
        let mut permitted = if effort.is_some() {
            self.efforts_any(c)?
        } else {
            self.permitted(c, tier)?
        };
        if self.policy(c)["preferred_when"]
            .as_str()
            .is_some_and(|s| s.starts_with(super::GENERATED_BACKUP))
            && (tier != "flagship" || !matches!(kind, "planning" | "design" | "consultation"))
        {
            permitted.retain(|e| e != "max");
        }
        if effort.is_some_and(|e| !permitted.iter().any(|v| v == e)) {
            return refuse(if basis == "auto:user_request" {
                "user_requested_effort_unavailable"
            } else {
                "pinned_effort_unavailable"
            });
        }
        let selected_effort = match effort {
            Some(e) => Some(e.to_owned()),
            None => {
                // The recorded capability rule: the worker's tier is its class, so the
                // capability is the tier's points plus the effort's rank, measured
                // against what the role's own tier asks at the planned effort.
                let plan = self.planned_effort(c, tier, &permitted, &decision, escalated, kind);
                decision["selection"] = json!({"rule":"cheapest_sufficient",
                    "cost_basis":decision["cost_basis"].as_str().unwrap_or("prior"),
                    "tier":tier,"effort":plan.effort,"target_effort":plan.target,
                    "capability":plan.capability,"required":plan.required,
                    "sufficient":plan.sufficient()});
                plan.effort
            }
        };
        let mut selected = self.selected(
            c,
            selected_effort.map_or(json!({}), |e| json!({"thought_level":e})),
            basis,
        )?;
        decision["chosen"] = json!(label(c));
        decision["chosen_connection_id"] = json!(c.connection_id());
        decision["tier"] = json!(tier);
        decision["rank_version"] = json!(16);
        selected.decision = decision;
        Ok(selected)
    }
    /// The effort one model runs at among its sufficient efforts (`sufficient`,
    /// lowest first): the lowest one at cold start, and with observed costs the one
    /// with the lowest observed cost per first-pass success. Every sufficient effort
    /// whose cost is observed competes (cost is measured per pair; a higher effort
    /// can be the cheaper one per success), costs within the tie band count as equal
    /// and then the lower effort wins, and an effort that history shows keeps
    /// needing rework gives way to one that does not. The lowest effort is the
    /// default and needs no observation: when it has no observed cost nothing can
    /// be compared and the lowest SUFFICIENT effort stands (never an insufficient
    /// lower one). `None` only when nothing is sufficient.
    fn cheapest_effort<'a>(
        &self,
        c: &Candidate,
        kind: &str,
        sufficient: &[&'a String],
    ) -> Option<&'a String> {
        use super::auto_policy as auto;
        let lowest = *sufficient.first()?;
        let costs = super::cost::table(&self.environment.state);
        let scope = if kind == "review" { "review" } else { "worker" };
        // `(effort, observed cost per first-pass success, history says it keeps
        // needing rework)`: a pair without reliable history is at the neutral prior.
        let priced = |e: &'a String| -> Option<(&'a String, f64, bool)> {
            let base = costs.cost(c.engine(), c.model(), e)?;
            let stat = self.history.stat(scope, kind, c.engine(), c.model(), e);
            let success = stat
                .filter(auto::HistoryStat::reliable)
                .map_or(auto::HISTORY_PRIOR, |h| h.p_ok);
            Some((
                e,
                base / success.max(0.2),
                stat.is_some_and(|h| h.demotes()),
            ))
        };
        // Nothing can be compared without the lowest effort's cost: cold start.
        if priced(lowest).is_none() {
            return Some(lowest);
        }
        let mut rows: Vec<_> = sufficient.iter().filter_map(|e| priced(*e)).collect();
        if rows.iter().any(|(_, _, weak)| !weak) {
            rows.retain(|(_, _, weak)| !weak);
        }
        let cheapest = rows
            .iter()
            .map(|(_, cost, _)| *cost)
            .fold(f64::INFINITY, f64::min);
        // `rows` keeps the lowest-first order, so the first within the tie band of
        // the cheapest is the lowest effort that costs about the same.
        rows.iter()
            .find(|(_, cost, _)| *cost <= cheapest * (1.0 + auto::COST_TIE))
            .map(|(e, _, _)| *e)
    }
    /// The effort an automatic worker or review route runs at, the target it
    /// was planned from and what that pair is worth: the complexity's effort (or
    /// the model's own ladder), a review's rerun target when higher, then the
    /// cheapest sufficient effort the model permits that is not below the target
    /// (see `cheapest_effort`; the lowest at cold start) and whose
    /// capability (the tier's points plus the effort's rank) still reaches what the
    /// role's own tier asks at that target. A model that cannot reach it runs at the
    /// lowest permitted effort not below the target (else its strongest) and the
    /// plan says it is not sufficient.
    fn planned_effort(
        &self,
        c: &Candidate,
        tier: &str,
        permitted: &[String],
        decision: &Value,
        escalated: bool,
        kind: &str,
    ) -> Planned {
        use super::auto_policy as auto;
        let ladder = self.policy(c)["effort_ladder"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let complexity = decision["complexity"].as_str().unwrap_or("normal");
        let index = complexity_effort_index(complexity);
        let target = if !ladder.is_empty()
            && self.policy(c)["tier_efforts"][self.effort_tier(c, tier)].is_null()
            && (tier == "light" || kind_in(&self.policy(c)["also_standard_for"], kind))
        {
            ladder[(index + usize::from(escalated)).min(ladder.len() - 1)]
                .as_str()
                .unwrap()
        } else {
            EFFORTS[index]
        };
        // A review asks for at least its own effort target (`review_effort`), within
        // what the model permits (its floor up to its maximum).
        let position = |e: &str| EFFORTS.iter().position(|v| *v == e).unwrap_or(0);
        let target = match decision["review_route"]["effort_target"].as_str() {
            Some(review) if kind == "review" && position(review) > position(target) => {
                EFFORTS[position(review)]
            }
            _ => target,
        };
        let class = auto::tier_index(tier).unwrap_or(1);
        // The role's own class: its tier at the planned effort is the requirement.
        let role_class = decision["role_tier"]
            .as_str()
            .and_then(|t| TIERS.iter().position(|v| *v == t))
            .map_or(class, |p| 3 - p);
        let required = auto::capability(role_class, auto::effort_index(target).unwrap_or(4));
        let worth = |e: &str| auto::capability(class, auto::effort_index(e).unwrap_or(4));
        let rank = |e: &str| EFFORTS.iter().position(|v| *v == e).unwrap_or(0);
        let mut sufficient: Vec<&String> = permitted
            .iter()
            .filter(|e| rank(e) >= rank(target) && worth(e) >= required)
            .collect();
        sufficient.sort_by_key(|e| rank(e));
        let effort = self
            .cheapest_effort(c, kind, &sufficient)
            // The requirement is out of reach on this tier: the effort follows the
            // work's own target (the lowest not below it, else the strongest).
            .or_else(|| permitted.iter().find(|e| rank(e) >= rank(target)))
            .or_else(|| permitted.last())
            .cloned();
        let capability = effort.as_deref().map_or_else(
            || auto::capability(class, auto::natural_effort(class)),
            worth,
        );
        let floor_met = effort.as_deref().is_none_or(|e| rank(e) >= rank(target));
        let costs = super::cost::table(&self.environment.state);
        let fully_priced = !sufficient.is_empty()
            && sufficient
                .iter()
                .all(|e| costs.cost(c.engine(), c.model(), e).is_some());
        Planned {
            effort,
            target: target.to_owned(),
            capability,
            required,
            floor_met,
            fully_priced,
        }
    }
    pub fn choose(
        &self,
        role: &str,
        node: &Value,
        evidence: &Evidence,
        escalated: bool,
        previous_engine: Option<&str>,
    ) -> CoreResult<SelectedRoute> {
        self.choose_with_context(
            role,
            node,
            evidence,
            escalated,
            previous_engine,
            &mut WorkerRouteContext::default(),
        )
    }

    pub(super) fn choose_with_context(
        &self,
        role: &str,
        node: &Value,
        evidence: &Evidence,
        escalated: bool,
        previous_engine: Option<&str>,
        context: &mut WorkerRouteContext,
    ) -> CoreResult<SelectedRoute> {
        self.deciding(|| {
            self.choose_snapshot(
                role,
                node,
                evidence,
                escalated,
                previous_engine,
                &mut *context,
            )
        })
    }
    fn choose_snapshot(
        &self,
        role: &str,
        node: &Value,
        evidence: &Evidence,
        escalated: bool,
        previous_engine: Option<&str>,
        context: &mut WorkerRouteContext,
    ) -> CoreResult<SelectedRoute> {
        context.block = Value::Null;
        if !ROLES.contains(&role.trim_start_matches("worker-")) {
            return refuse("unknown_session_role");
        }
        let role_name = role.trim_start_matches("worker-");
        let kind = effective_kind(&self.rules, role, node);
        if !KINDS.contains(&kind) {
            return refuse("invalid_work_kind");
        }
        let complexity = node["complexity"].as_str().unwrap_or("normal");
        if !["low", "normal", "high"].contains(&complexity) {
            return refuse("invalid_complexity");
        }
        let target_tier = node_tier(node, role, complexity, escalated);
        let matching_tier = |c: &Candidate| {
            let placed = self.placed(c);
            tier_order(target_tier)
                .iter()
                .copied()
                .find(|t| placed.contains(t))
                .or_else(|| placed.first().copied())
        };
        let hint = node["model"].as_str().unwrap_or("auto");
        let (grant, changed, revocation) = self.consent(role, kind, hint, evidence);
        let mut decision = json!({"role":role,"model_hint":hint,"model_hint_reason":node["model_reason"],
            "complexity":complexity,"role_tier":TIERS[node_tier(node,role,complexity,escalated)],"escalated":escalated});
        if let Some(changed) = changed {
            decision["project_instruction"] = changed;
        }
        if let Some(revocation) = revocation {
            decision["user_model_request"] = revocation;
        }
        if let Some(mut grant) = grant {
            if grant["effort_ambiguous"] == true {
                return refuse("user_requested_effort_ambiguous");
            }
            let route = grant["family"].as_str().unwrap();
            // Purpose requirements override a hint; non-purpose user consent is exact-hint only.
            let c = self.named_connection(
                self.candidates.iter().filter(|c| {
                    label(c) == route
                        && self.allowed(c, true)
                        && self.window_open(c)
                        && self.blocked(c, evidence).is_none()
                }),
                grant["effort"].as_str(),
                "user_requested_route_unavailable",
                "user_requested_effort_unavailable",
            )?;
            let tier =
                matching_tier(c).ok_or(CoreError::Refused("user_requested_route_unavailable"))?;
            let source = if grant["source"] == "project_instruction" {
                "project_instruction"
            } else {
                "user_request"
            };
            grant["status"] = json!("honoured");
            decision["basis"] = json!(source);
            decision["decided_by"] = json!(source);
            decision["model_hint_status"] = json!("honoured");
            decision["user_model_request"] = grant.clone();
            if source == "project_instruction" {
                decision["project_instruction"] = grant.clone();
            }
            return self.resolved(
                c,
                tier,
                grant["effort"].as_str(),
                "auto:user_request",
                decision,
                escalated,
                kind,
            );
        }
        let (affinity, configured) = self.affinity(kind);
        if kind == "implementation_frontend_design" && affinity.is_none() {
            return refuse("no_available_route");
        }
        let has_kind_list = self.rules["models"].as_object().is_some_and(|engines| {
            engines.values().any(|engine| {
                engine["policy"].as_object().is_some_and(|models| {
                    models.values().any(|p| kind_in(&p["preferred_for"], kind))
                })
            })
        });
        let pins = &self.rules["pin"];
        let exact_pin = pins.get(role).or_else(|| pins.get(role_name));
        let mut pin = exact_pin.or_else(|| pins.get("*")).and_then(Value::as_str);
        let mandatory_review = role_name == "code-reviewer";
        let consultant = role_name == "senior-consultant";
        let strict = has_kind_list || mandatory_review || consultant;
        if exact_pin.is_none() && (strict || escalated) {
            if let Some(wildcard) = pin {
                let route = wildcard.rsplit_once(':').map_or(wildcard, |(r, _)| r);
                let listed = route.split_once('/').is_some_and(|(engine, model)| {
                    kind_in(
                        &self.rules["models"][engine]["policy"][model]["preferred_for"],
                        kind,
                    )
                });
                if !listed {
                    decision["wildcard_pin_status"] = json!("ignored:off_kind");
                    pin = None;
                }
            }
        }
        if let Some(pin) = pin {
            let (route, effort) = pin
                .rsplit_once(':')
                .map_or((pin, None), |(r, e)| (r, Some(e)));
            let c = self.named_connection(
                self.candidates.iter().filter(|c| {
                    label(c) == route
                        && self.allowed(c, true)
                        && self.window_open(c)
                        && self.blocked(c, evidence).is_none()
                        && (kind != "implementation_frontend_design"
                            || Some(c.engine()) == affinity)
                }),
                effort,
                "pinned_route_unavailable",
                "pinned_effort_unavailable",
            )?;
            let tier = matching_tier(c).ok_or(CoreError::Refused("policy_missing"))?;
            if tier == "flagship" && !escalated {
                return refuse("pinned_route_unavailable");
            }
            decision["basis"] = json!("pin");
            decision["decided_by"] = json!("pin");
            decision["model_hint_status"] = json!(if hint == "auto" {
                "auto"
            } else if escalated {
                "ignored:escalated"
            } else {
                "ignored:pinned"
            });
            decision["effort_basis"] = json!(if effort.is_some() {
                "pin:explicit_effort"
            } else {
                "pin"
            });
            return self.resolved(c, tier, effort, "auto:pin", decision, escalated, kind);
        }
        let listed = |c: &Candidate| kind_in(&self.policy(c)["preferred_for"], kind);
        let allowed_automatically = |c: &Candidate| {
            self.allowed(c, true) && self.window_open(c) && self.automatic(c).is_none()
        };
        let base_role_tier = node_tier(node, role, complexity, false);
        let mut role_tier = node_tier(node, role, complexity, escalated);
        // The owner names the senior consultant's models explicitly (Preferred work:
        // consultation); their tier never excludes them, so Frontier-only models qualify.
        if consultant && kind == "consultation" {
            role_tier = 0;
        }
        let stretch_allowed = base_tier(role) >= 2 && complexity != "high" && base_role_tier == 2;
        let stretches = |c: &Candidate| {
            stretch_allowed
                && self.placed(c).contains(&"light")
                && kind_in(&self.policy(c)["also_standard_for"], kind)
        };
        let serves = |c: &Candidate, tier: &str| {
            self.placed(c).contains(&tier) || tier == "standard" && stretches(c)
        };
        let supported = |c: &Candidate, tier: &str| self.permitted(c, tier).is_ok();
        // A live hold is a typed provider refusal of its exact route. Provider
        // credits never lift it: it ends by expiry and the single probe.
        let held = |c: &Candidate| {
            context
                .held
                .iter()
                .any(|key| key.0 == c.engine() && key.1 == c.connection_id() && key.2 == c.model())
        };
        let mut usable = Vec::new();
        let mut unavailable = Vec::new();
        let mut non_availability_block = false;
        // Routes whose hot plan percentage is moot because purchased provider credits
        // cover them. Their usage is `None` in `usable` (it is not a ranking value), but
        // they are not unknown ones: the usage comparison of the other routes stays on.
        let mut credit_covered_routes: BTreeSet<String> = BTreeSet::new();
        for c in self
            .candidates
            .iter()
            .filter(|c| allowed_automatically(c) && (!strict || listed(c)))
        {
            let tiers = tier_order(role_tier);
            if !tiers.iter().any(|t| serves(c, t)) {
                continue;
            }
            if strict && !tiers.iter().any(|t| serves(c, t) && supported(c, t)) {
                non_availability_block = true;
                continue;
            }
            // The same hold decision as the route menu: every unexpired provider
            // refusal still blocks, whatever credits the rollout shows.
            let blocked = self.blocked(c, evidence);
            let (usage, availability) = if let Some(event) = blocked {
                (None, provider_unavailability(event))
            } else if strict && held(c) {
                (None, Some("provider_hold"))
            } else {
                let view = self.usage_view(c)?;
                if view.covered {
                    credit_covered_routes.insert(c.route_id().to_owned());
                }
                (view.ranked(), view.exhausted.then_some("quota_exhausted"))
            };
            if let Some(reason) = availability {
                unavailable.push(
                    json!({"route":label(c),"connection_id":c.connection_id(),"reason":reason}),
                );
            } else if blocked.is_some() {
                non_availability_block = true;
            } else {
                usable.push((c, usage));
            }
        }
        // A generated policy names the exact primary for each backup work kind.
        // Evaluate against the actual candidate set, after availability, holds,
        // supported tiers and the retry evidence have been evaluated.
        let generated = |c: &Candidate| {
            let policy = self.policy(c);
            policy["preferred_when"]
                .as_str()
                .and_then(|s| s.strip_prefix(super::GENERATED_BACKUP))
                .map(str::to_owned)
        };
        if escalated
            && usable
                .iter()
                .any(|(c, _)| stretches(c) && supported(c, "standard"))
        {
            role_tier = 2;
        }

        let mut order = tier_order(role_tier);
        let target = TIERS[role_tier];
        decision["work_kind_policy"] = json!({
            "work_kind": kind, "target_tier": target,
            "owner_list_exists": has_kind_list,
            "mode": if strict { "listed_only" } else { "no_owner_list" }
        });

        // Availability failover is exceptional, not a quality escalation: an
        // otherwise eligible listed route must have positive availability
        // evidence and no reachable listed route may be blocked for other reasons.
        let mut failover = false;
        if strict
            && usable.is_empty()
            && !consultant
            && !non_availability_block
            && !unavailable.is_empty()
        {
            let mut alternatives = Vec::new();
            for tier in order.iter().copied().filter(|tier| {
                let index = TIERS.iter().position(|t| t == tier).unwrap();
                index.abs_diff(role_tier) <= 1 && (index != 0 || role_tier == 0)
            }) {
                for c in self.candidates.iter().filter(|c| {
                    allowed_automatically(c)
                        && !listed(c)
                        && self.placed(c).contains(&tier)
                        && (target == "flagship" || !self.placed(c).contains(&"flagship"))
                        && supported(c, tier)
                        && self.blocked(c, evidence).is_none()
                        && !held(c)
                }) {
                    let view = self.usage_view(c)?;
                    if !view.exhausted {
                        if view.covered {
                            credit_covered_routes.insert(c.route_id().to_owned());
                        }
                        alternatives.push((tier, c, view.ranked()));
                    }
                }
            }
            // Prefer an independent model across the permitted fallback tiers.
            // The remaining order is the existing target-then-adjacent tier order.
            if mandatory_review {
                let authors = node["avoid_routes"].as_array();
                let authored = |c: &Candidate| {
                    authors.is_some_and(|routes| {
                        routes
                            .iter()
                            .any(|r| r["model"].as_str() == Some(c.model()))
                    })
                };
                if alternatives.iter().any(|(_, c, _)| !authored(c)) {
                    alternatives.retain(|(_, c, _)| !authored(c));
                }
            }
            if let Some(&(tier, _, _)) = alternatives.first() {
                let index = TIERS.iter().position(|t| *t == tier).unwrap();
                order = &TIERS[index..=index];
                usable.extend(
                    alternatives
                        .into_iter()
                        .filter(|(t, _, _)| *t == tier)
                        .map(|(_, c, usage)| (c, usage)),
                );
                failover = true;
                decision["work_kind_policy"]["mode"] = json!("availability_failover");
                decision["availability_failover"] = json!({
                    "work_kind":kind,"target_tier":target,"fallback_tier":tier,
                    "unavailable_listed_routes":unavailable,
                });
            }
        }
        if strict && usable.is_empty() && node.get("retry_route").is_none() {
            context.block = json!({
                "work_kind":kind,"target_tier":target,"owner_list_exists":has_kind_list,
                "message":format!("No usable model is listed for {kind} work (target tier: {target})."),
            });
            return refuse(cortex_core::lifecycle::automatic::NO_MODEL_LISTED_FOR_WORK_KIND);
        }
        let purpose = |c: &Candidate| {
            let p = self.policy(c);
            if p["preferred_when"].is_null()
                || generated(c).is_some()
                || kind == "implementation_frontend_design"
            {
                kind_in(&p["preferred_for"], kind)
            } else {
                !escalated
                    && hint == label(c)
                    && (kinds(&p["preferred_for"]).is_empty() || kind_in(&p["preferred_for"], kind))
            }
        };

        let matches_hint = |c: &Candidate| hint == label(c) || hint == c.engine();
        let off_kind_hint = strict
            && !failover
            && !usable.iter().any(|(c, _)| matches_hint(c))
            && self
                .candidates
                .iter()
                .any(|c| matches_hint(c) && !listed(c));
        let mut review_hint_dropped = None;
        if kind == "review" && failover && !mandatory_review {
            // Keep the required review effort. Independence is reported for
            // the actual choice, but does not diversify an off-list fallback.
            let (rerun, effort) = review_effort(node);
            decision["review_route"] = json!({
                "rule":"availability_failover","rerun":rerun,"effort_target":effort
            });
        } else if kind == "review" {
            let hinted_before = usable.iter().any(|(c, _)| matches_hint(c));
            decision["review_route"] = review_candidates(&mut usable, node, strict);
            if hinted_before && !usable.iter().any(|(c, _)| matches_hint(c)) {
                review_hint_dropped = Some("ignored:review_independence");
            }
        } else if let Some(avoid) = node["avoid_routes"]
            .as_array()
            .filter(|a| !failover && !a.is_empty())
        {
            // Other independence-constrained work: leave only routes on another model when
            // one exists, then prefer another engine among them.
            let models: BTreeSet<&str> = avoid.iter().filter_map(|a| a["model"].as_str()).collect();
            let engines: BTreeSet<&str> =
                avoid.iter().filter_map(|a| a["engine"].as_str()).collect();
            if usable.iter().any(|(c, _)| !models.contains(c.model())) {
                usable.retain(|(c, _)| !models.contains(c.model()));
                if usable.iter().any(|(c, _)| !engines.contains(c.engine())) {
                    usable.retain(|(c, _)| !engines.contains(c.engine()));
                }
            }
        }
        // Independence constraints above can rule out a healthy primary. Do
        // not hide its backup before the runtime has evaluated those constraints.
        let available: BTreeSet<_> = usable.iter().map(|(c, _)| label(c)).collect();
        usable.retain(|(c, _)| {
            generated(c).is_none_or(|entries| {
                !entries
                    .split(';')
                    .filter_map(|row| row.split_once('='))
                    .any(|(work, primary)| work == kind && available.contains(primary))
            })
        });
        let meaningfully_worse =
            |preferred: &Vec<(&Candidate, Option<f64>)>, all: &Vec<(&Candidate, Option<f64>)>| {
                let p = preferred
                    .iter()
                    .map(|(_, v)| *v)
                    .collect::<Option<Vec<_>>>();
                let all = all.iter().map(|(_, v)| *v).collect::<Option<Vec<_>>>();
                match (p, all) {
                    (Some(p), Some(all)) if !p.is_empty() && !all.is_empty() => {
                        let p = p.into_iter().fold(f64::INFINITY, f64::min);
                        let best = all.into_iter().fold(f64::INFINITY, f64::min);
                        p >= 95.0 && p - best > 10.0
                    }
                    _ => false,
                }
            };
        if kind == "implementation_frontend_design" {
            if usable
                .iter()
                .any(|(c, _)| Some(c.engine()) == affinity && order.iter().any(|t| serves(c, t)))
            {
                usable.retain(|(c, _)| Some(c.engine()) == affinity);
            }
            let preferred: Vec<_> = usable
                .iter()
                .filter(|(c, _)| purpose(c) && order.iter().any(|t| serves(c, t)))
                .cloned()
                .collect();
            if !preferred.is_empty() && !meaningfully_worse(&preferred, &usable) {
                usable = preferred;
            }
        }
        // A named assignment already ran. Owner requests and pins above still
        // take precedence. Apply the same eligibility and independence checks,
        // but never let a hold, loss or changed ranking replace its model.
        if let Some(prior) = node.get("retry_route") {
            usable.retain(|(c, _)| {
                prior["engine"] == c.engine() && prior["model"] == c.model() && !held(c)
            });
            if usable.is_empty() {
                context.block = json!({"work_kind":kind,"target_tier":target,
                    "retry_route":prior,"unavailable":unavailable});
                return refuse("worker_reassignment_required");
            }
            decision["retry_route"] = prior.clone();
        }
        let costs = super::cost::table(&self.environment.state);
        // The role's own tier is what every pair's capability is measured against.
        decision["role_tier"] = json!(TIERS[role_tier]);
        let pool_of = |tier: &str| -> Vec<_> {
            usable
                .iter()
                .filter(|(c, _)| failover || serves(c, tier) && (!strict || supported(c, tier)))
                .cloned()
                .collect()
        };
        let plan_at = |c: &Candidate, tier: &str| -> Option<Planned> {
            let mut permitted = self.permitted(c, tier).ok()?;
            if generated(c).is_some()
                && (tier != "flagship" || !matches!(kind, "planning" | "design" | "consultation"))
            {
                permitted.retain(|e| e != "max");
            }
            Some(self.planned_effort(c, tier, &permitted, &decision, escalated, kind))
        };
        // The first tier of the owner's order that holds a sufficient pair; when no
        // tier does, the first tier with any candidate (it runs its strongest pair).
        let mut sufficient_tier = None;
        let mut first_tier = None;
        for tier in order.iter().copied() {
            let pool = pool_of(tier);
            if pool.is_empty() {
                continue;
            }
            first_tier.get_or_insert(tier);
            if pool
                .iter()
                .any(|(c, _)| plan_at(c, tier).is_some_and(|p| p.sufficient()))
            {
                sufficient_tier = Some(tier);
                break;
            }
        }
        let Some(chosen_tier) = sufficient_tier.or(first_tier) else {
            return refuse("no_available_route");
        };
        for tier in order {
            let tier: &'static str = tier;
            if tier != chosen_tier {
                continue;
            }
            let mut candidates: Vec<_> = pool_of(tier);
            // Every pair is a model at one effort: the effort each candidate would
            // run at on this tier, and whether that pair is sufficient.
            let mut options: BTreeMap<String, (&'static str, Planned)> = BTreeMap::new();
            for (c, _) in &candidates {
                if let Some(p) = plan_at(c, tier) {
                    options.insert(c.route_id().to_owned(), (tier, p));
                }
            }
            let sufficient_in = |options: &BTreeMap<String, (&'static str, Planned)>,
                                 c: &Candidate| {
                options
                    .get(c.route_id())
                    .is_some_and(|(_, p)| p.sufficient())
            };
            // A pair that cannot reach the requirement never competes with one that can.
            if candidates.iter().any(|(c, _)| sufficient_in(&options, c)) {
                candidates.retain(|(c, _)| sufficient_in(&options, c));
            }
            // With every sufficient pair priced from observed consumption, the pairs
            // of the other permitted tiers compete as well: a model at a higher
            // effort in another tier can be the cheaper sufficient one. Without
            // full observation (cold start) only the first viable tier competes.
            let mut cross_tier = false;
            if !failover {
                let tie = (1.0 + super::auto_policy::COST_TIE).ln();
                let mut all_priced = true;
                let mut wider = Vec::new();
                let mut wider_options = BTreeMap::new();
                for (c, usage) in &usable {
                    let mut sufficient_somewhere = false;
                    // Every sufficient pair of the route must have an observed cost for
                    // the comparison to count: an unpriced pair is the cold-start one.
                    let mut route_priced = true;
                    let mut best: Option<(i64, usize, &'static str, Planned)> = None;
                    for (position, t) in order.iter().copied().enumerate() {
                        if !(serves(c, t) && (!strict || supported(c, t))) {
                            continue;
                        }
                        let Some(p) = plan_at(c, t).filter(Planned::sufficient) else {
                            continue;
                        };
                        sufficient_somewhere = true;
                        // A placement whose sufficient efforts are not all observed was
                        // decided at cold start (its lowest sufficient effort), however
                        // its chosen effort happens to be priced.
                        if !p.fully_priced {
                            route_priced = false;
                            continue;
                        }
                        // The same price the effort choice and the candidate order use:
                        // observed cost, scaled by the reliable first-pass rate of this
                        // pair (a pair without reliable history is unscaled).
                        let Some(cost) = p.effort.as_deref().and_then(|e| {
                            let base = costs.cost(c.engine(), c.model(), e)?;
                            let success = self
                                .history
                                .stat(
                                    if kind == "review" { "review" } else { "worker" },
                                    kind,
                                    c.engine(),
                                    c.model(),
                                    e,
                                )
                                .filter(super::auto_policy::HistoryStat::reliable)
                                .map_or(super::auto_policy::HISTORY_PRIOR, |h| h.p_ok);
                            Some(base * super::auto_policy::HISTORY_PRIOR / success.max(0.2))
                        }) else {
                            route_priced = false;
                            continue;
                        };
                        let bucket = (cost.max(1e-12).ln() / tie).floor() as i64;
                        if best
                            .as_ref()
                            .is_none_or(|(b, at, _, _)| (bucket, position) < (*b, *at))
                        {
                            best = Some((bucket, position, t, p));
                        }
                    }
                    if !sufficient_somewhere {
                        continue;
                    }
                    let Some((_, _, t, p)) = best.filter(|_| route_priced) else {
                        all_priced = false;
                        break;
                    };
                    wider_options.insert(c.route_id().to_owned(), (t, p));
                    wider.push((*c, *usage));
                }
                let differs = wider.len() != candidates.len()
                    || wider.iter().any(|(c, _)| {
                        options.get(c.route_id()).map(|(t, _)| *t)
                            != wider_options.get(c.route_id()).map(|(t, _)| *t)
                    });
                // A single route competes with itself across tiers: distinct sufficient
                // pairs on one route are compared like pairs of different routes.
                if all_priced && !wider.is_empty() && differs {
                    candidates = wider;
                    options = wider_options;
                    cross_tier = true;
                }
            }
            let option_tiers: BTreeSet<&str> = options
                .values()
                .map(|(t, _)| *t)
                .chain(std::iter::once(tier))
                .collect();
            let preferred: Vec<_> = candidates
                .iter()
                .filter(|(c, _)| purpose(c))
                .cloned()
                .collect();
            let purpose_active =
                !preferred.is_empty() && !meaningfully_worse(&preferred, &candidates);
            let hinted: Vec<_> = candidates
                .iter()
                .filter(|(c, _)| hint == label(c) || hint == c.engine())
                .cloned()
                .collect();
            let hint_active = !escalated
                && !hinted.is_empty()
                && !(hinted.iter().all(|(_, u)| hot(*u))
                    && candidates.iter().any(|(_, u)| !hot(*u)));
            let provider = node["provider"].as_str().filter(|s| *s != "auto");
            let provider_candidates: Vec<_> = candidates
                .iter()
                .filter(|(c, _)| Some(c.engine()) == provider)
                .cloned()
                .collect();
            let provider_active = provider.is_some()
                && !provider_candidates.is_empty()
                && !meaningfully_worse(&provider_candidates, &candidates);
            let configured_preferred = !failover
                && self.rules["models"].as_object().is_some_and(|engines| {
                    engines.iter().any(|(engine, config)| {
                        config["tiers"].as_object().is_some_and(|models| {
                            models.iter().any(|(model, ts)| {
                                let p = &config["policy"][model];
                                tiers(ts).iter().any(|t| option_tiers.contains(t))
                                    && (!strict || kind_in(&p["preferred_for"], kind))
                                    && if p["preferred_when"].is_null()
                                        || p["preferred_when"]
                                            .as_str()
                                            .is_some_and(|s| s.starts_with(super::GENERATED_BACKUP))
                                        || kind == "implementation_frontend_design"
                                    {
                                        kind_in(&p["preferred_for"], kind)
                                    } else {
                                        !escalated
                                            && hint == format!("{engine}/{model}")
                                            && (kinds(&p["preferred_for"]).is_empty()
                                                || kind_in(&p["preferred_for"], kind))
                                    }
                            })
                        })
                    })
                });
            let usage_scope = if purpose_active {
                preferred.clone()
            } else if configured_preferred {
                Vec::new()
            } else {
                candidates.clone()
            };
            // A credit-covered route has no comparable usage, but it does not switch the
            // comparison off for the others: it takes the neutral usage of the routes
            // that can be compared (like the coordinator and short-text paths), so the
            // other accounts keep their usage order. Unknown usage (no observation, no
            // credits) still disables the comparison, and so does a scope with nothing
            // comparable in it.
            let is_covered = |c: &Candidate| credit_covered_routes.contains(c.route_id());
            let usage_active = !usage_scope.is_empty()
                && usage_scope
                    .iter()
                    .all(|(c, u)| u.is_some() || is_covered(c))
                && usage_scope.iter().any(|(_, u)| u.is_some());
            let neutral_usage = super::auto_policy::neutral_usage(
                usage_scope
                    .iter()
                    .filter(|(c, _)| !is_covered(c))
                    .filter_map(|(_, u)| *u),
            );
            // The usage sort key of a candidate in the scope: its real plan usage, or the
            // neutral usage for a covered route (0 when nothing is comparable).
            let usage_key = |x: &(&Candidate, Option<f64>)| -> f64 {
                if usage_active
                    && usage_scope
                        .iter()
                        .any(|(c, _)| c.route_id() == x.0.route_id())
                {
                    if is_covered(x.0) {
                        neutral_usage.unwrap_or(0.0)
                    } else {
                        x.1.unwrap_or(0.0)
                    }
                } else {
                    0.0
                }
            };
            // Cheapest sufficient: when every candidate in the usage scope has a
            // calibrated observed cost at the effort it would run at, the cheaper
            // one wins before plan usage is considered (costs within 10% are one
            // bucket). Without full observation nothing changes (cold start).
            // What this project's own history says about the candidate at the effort
            // it would run at, for this kind of work (none: cold start).
            let history_of = |c: &Candidate| -> Option<super::auto_policy::HistoryStat> {
                let (_, plan) = options.get(c.route_id())?;
                self.history.stat(
                    if kind == "review" { "review" } else { "worker" },
                    kind,
                    c.engine(),
                    c.model(),
                    plan.effort.as_deref().unwrap_or("default"),
                )
            };
            // Observed cost per first-pass success: a candidate without reliable
            // history is taken at the neutral prior, so with no history anywhere the
            // order is exactly the observed-cost order.
            let cost_of = |c: &Candidate| -> Option<f64> {
                let (_, plan) = options.get(c.route_id())?;
                let base = costs.cost(c.engine(), c.model(), plan.effort.as_deref()?)?;
                let success = history_of(c)
                    .filter(super::auto_policy::HistoryStat::reliable)
                    .map_or(super::auto_policy::HISTORY_PRIOR, |h| h.p_ok);
                Some(base / success.max(0.2))
            };
            // Candidates that keep needing rework for this kind of work go after the
            // others of the same preference, never ahead of a hard rule.
            let weak: BTreeSet<String> = candidates
                .iter()
                .filter(|(c, _)| history_of(c).is_some_and(|h| h.demotes()))
                .map(|(c, _)| c.route_id().to_owned())
                .collect();
            let weak_active = !weak.is_empty() && weak.len() < candidates.len();
            let scope_costs: Vec<(String, f64)> = usage_scope
                .iter()
                .filter_map(|(c, _)| cost_of(c).map(|v| (c.route_id().to_owned(), v)))
                .collect();
            let cost_active = !usage_scope.is_empty()
                && usage_scope.len() > 1
                && scope_costs.len() == usage_scope.len();
            let bucket = |c: &Candidate| -> i64 {
                scope_costs
                    .iter()
                    .find(|(id, _)| id == c.route_id())
                    .filter(|_| cost_active)
                    .map_or(0, |(_, v)| {
                        (v.max(1e-12).ln() / (1.0 + super::auto_policy::COST_TIE).ln()).floor()
                            as i64
                    })
            };
            decision["cost_basis"] = json!(if cost_active { "observed" } else { "prior" });
            // Plan pace: when this pool mixes unlimited and plan-limited routes, a plan
            // whose weekly limit covers the work goes before the unlimited routes and one
            // that does not goes after them (`availability::pace_classes`). Every class is
            // zero when the owner marked nothing unlimited, so nothing else changes.
            let pace_class: BTreeMap<String, u8> = {
                let routes: Vec<&Candidate> = candidates.iter().map(|(c, _)| *c).collect();
                routes
                    .iter()
                    .zip(self.pace_classes(&routes))
                    .map(|(c, class)| (c.route_id().to_owned(), class))
                    .collect()
            };
            let paced = |c: &Candidate| pace_class.get(c.route_id()).copied().unwrap_or(0);
            // A saved session of an earlier node this node could continue on this
            // route (same engine, model and effort, and room in the route's window).
            // Only a tie-break among routes that already qualify: the pool above is
            // the owner's rules, tier, effort, quota and availability.
            let warm = |c: &Candidate| -> Option<&cortex_core::session_resume::Candidate> {
                let window = c.entry["context_window_tokens"].as_u64().filter(|w| *w > 0);
                let effort = options
                    .get(c.route_id())
                    .and_then(|(_, p)| p.effort.as_deref());
                context.warm.iter().find(|w| {
                    w.engine == c.engine()
                        && w.model == c.model()
                        && w.parameters["thought_level"].as_str() == effort
                        && match (w.context_tokens, window) {
                            (None, _) => true,
                            (Some(used), Some(window)) => {
                                cortex_core::session_resume::fits_window(used, window)
                            }
                            (Some(_), None) => w.context_basis == Some("reported"),
                        }
                })
            };
            let key = |(c, u): &(&Candidate, Option<f64>)| {
                (
                    u8::from(!(provider_active && Some(c.engine()) == provider)),
                    u8::from(!(purpose_active && purpose(c))),
                    u8::from(!(hint_active && (hint == label(c) || hint == c.engine()))),
                    u8::from(hot(*u)),
                    paced(c),
                    u8::from(
                        !(escalated
                            && !failover
                            && previous_engine.is_some_and(|e| e != c.engine())),
                    ),
                    u8::from(warm(c).is_none()),
                    u8::from(Some(c.engine()) != affinity),
                )
            };
            candidates.sort_by(|a, b| {
                key(a)
                    .cmp(&key(b))
                    .then_with(|| {
                        let is_weak = |c: &Candidate| weak_active && weak.contains(c.route_id());
                        is_weak(a.0).cmp(&is_weak(b.0))
                    })
                    .then_with(|| bucket(a.0).cmp(&bucket(b.0)))
                    .then_with(|| usage_key(a).total_cmp(&usage_key(b)))
                    .then_with(|| {
                        self.candidates
                            .iter()
                            .position(|c| c.route_id() == a.0.route_id())
                            .cmp(
                                &self
                                    .candidates
                                    .iter()
                                    .position(|c| c.route_id() == b.0.route_id()),
                            )
                    })
            });
            let c = candidates[0].0;
            let decided_by = if candidates.len() == 1 {
                "only_candidate"
            } else {
                let a = key(&candidates[0]);
                let b = key(&candidates[1]);
                if a.0 != b.0 {
                    "preference"
                } else if a.1 != b.1 {
                    "purpose"
                } else if a.2 != b.2 {
                    "hint"
                } else if a.3 != b.3 {
                    "quota"
                } else if a.4 != b.4 {
                    "plan_pace"
                } else if a.5 != b.5 {
                    "diversify"
                } else if a.6 != b.6 {
                    "warm_session"
                } else if a.7 != b.7 {
                    "affinity"
                } else if weak_active
                    && weak.contains(candidates[0].0.route_id())
                        != weak.contains(candidates[1].0.route_id())
                {
                    "history"
                } else if cost_active && bucket(candidates[0].0) != bucket(candidates[1].0) {
                    "cost"
                } else if usage_active && usage_key(&candidates[0]) != usage_key(&candidates[1]) {
                    "used_percent"
                } else {
                    "engine_order"
                }
            };
            decision["decided_by"] = json!(decided_by);
            match warm(c) {
                Some(w) => {
                    decision["warm_session"] = json!({"kind":w.kind.as_str(),
                        "from_assignment":w.holder_assignment,"context_tokens":w.context_tokens,
                        "context_basis":w.context_basis});
                }
                None if !context.warm.is_empty() => {
                    decision["warm_session"] = json!({"available":false,
                        "reason":"no_eligible_route_matches"});
                }
                None => {}
            }
            if weak_active {
                decision["history"] =
                    json!({"applied":true,"demoted":weak.iter().collect::<Vec<_>>()});
            }
            decision["used_percent_compared"] = json!(usage_active);
            decision["role_tier"] = json!(TIERS[role_tier]);
            if hint != "auto"
                && self
                    .candidates
                    .iter()
                    .any(|c| label(c) == hint && self.placed(c).contains(&"flagship"))
                && decision.get("user_model_request").is_none()
            {
                decision["user_model_request"] = json!({"status":"not_requested_by_user"});
            }
            let hint_status = if hint == "auto" {
                "auto"
            } else if escalated {
                "ignored:escalated"
            } else if off_kind_hint && !purpose_active {
                "ignored:off_kind"
            } else if off_kind_hint
                || purpose_active && !hinted.is_empty() && !hinted.iter().any(|(c, _)| purpose(c))
            {
                "ignored:owner_preferred"
            } else if let Some(reason) = review_hint_dropped.filter(|_| hinted.is_empty()) {
                reason
            } else if hint_active {
                "honoured"
            } else if !hinted.is_empty() {
                "ignored:near_quota_limit"
            } else {
                "ignored:tier_mismatch"
            };
            decision["model_hint_status"] = json!(hint_status);
            decision["basis"] = json!(if failover {
                "availability_failover"
            } else {
                "rank"
            });
            decision["affinity"] = json!({"work_kind":kind,"engine":affinity,"source":if configured{"routing.json"}else{"default"}});
            decision["purpose"] = json!({"work_kind":kind,"status":if purpose_active{"honoured"}else if preferred.is_empty(){"none"}else{"ignored:near_quota_limit"},
                "preferred":preferred.iter().map(|(c,_)|label(c)).collect::<Vec<_>>()});
            // Routes whose hot plan percentage is moot because provider credits cover
            // them: the usage comparison is dropped for the scope, not faked.
            let credit_covered: Vec<String> = usage_scope
                .iter()
                .filter(|(c, _)| is_covered(c))
                .map(|(c, _)| label(c))
                .collect();
            decision["usage"] = json!({"compared":usage_active,"active":usage_active,"credit_covered":credit_covered,"status":if usage_active{"active"}else if !credit_covered.is_empty(){"not_applied:credit_covered"}else if configured_preferred{"not_applied:owner_preferred_unavailable"}else{"unavailable"},
                "scope":if purpose_active{"preferred"}else if configured_preferred{"none"}else{"all"},"threshold":95,"role":"tie_breaker"});
            decision["pair_scope"] = json!(if cross_tier { "cross_tier" } else { "tier" });
            decision["candidates"]=json!(candidates.iter().map(|(c,u)|json!({"route":label(c),"connection_id":c.connection_id(),"used_percent":u,
                "tier":options.get(c.route_id()).map(|(t,_)| *t),
                "effort":options.get(c.route_id()).and_then(|(_,p)| p.effort.clone())})).collect::<Vec<_>>());
            let basis = if failover {
                "auto:availability_failover"
            } else {
                "auto"
            };
            let tier = options.get(c.route_id()).map_or(tier, |(t, _)| *t);
            return self.resolved(c, tier, None, basis, decision, escalated, kind);
        }
        refuse("no_available_route")
    }
}
#[cfg(test)]
mod credit_tests {
    use super::{credit_balance, credit_state, credits_in, CreditKind, Credits};
    use serde_json::{json, Value};
    fn seen(credits: Value) -> Value {
        json!({"primary":{"used":100.0},"credits":credits})
    }
    /// Provider-shaped rollout `rate_limits.credits` objects (`has_credits`,
    /// `unlimited`, `balance` as a decimal string) through the one sufficiency rule:
    /// the provider's consistent `unlimited` signal and a finite positive purchased
    /// balance both cover the work (the balance lifts the plan's 100% limit while it
    /// remains); no credits, an empty or contradictory balance and an unreadable
    /// observation never do.
    #[test]
    fn unlimited_and_a_positive_purchased_balance_cover_the_work() {
        let credits = |has: Value, unlimited: Value, balance: Value| {
            seen(json!({"has_credits":has,"unlimited":unlimited,"balance":balance}))
        };
        let table: Vec<(&str, Value, &str)> = vec![
            // A finite positive balance: no floor, however large or small.
            (
                "one credit",
                credits(json!(true), json!(false), json!("1.0")),
                "sufficient",
            ),
            (
                "integer balance",
                credits(json!(true), json!(false), json!("1")),
                "sufficient",
            ),
            (
                "large balance",
                credits(json!(true), json!(false), json!("42809.5")),
                "sufficient",
            ),
            (
                "huge balance",
                credits(json!(true), json!(false), json!("99999999")),
                "sufficient",
            ),
            (
                "numeric balance",
                credits(json!(true), json!(false), json!(2.5)),
                "sufficient",
            ),
            (
                "padded",
                credits(json!(true), json!(false), json!(" 3.0 ")),
                "sufficient",
            ),
            (
                "tiny balance",
                credits(json!(true), json!(false), json!("0.001")),
                "sufficient",
            ),
            // Contradictory: the provider says it has credits and an empty balance.
            (
                "presence, zero balance",
                credits(json!(true), json!(false), json!("0")),
                "unknown",
            ),
            (
                "presence, negative balance",
                credits(json!(true), json!(false), json!("-5.0")),
                "unknown",
            ),
            (
                "provider says none",
                credits(json!(false), json!(false), json!("0")),
                "none",
            ),
            (
                "none, no balance",
                credits(json!(false), json!(false), json!(null)),
                "none",
            ),
            (
                "none, malformed balance",
                credits(json!(false), json!(false), json!("lots")),
                "none",
            ),
            (
                "none despite a balance",
                credits(json!(false), json!(false), json!("50")),
                "unknown",
            ),
            (
                "unlimited",
                credits(json!(true), json!(true), json!(null)),
                "sufficient",
            ),
            (
                "unlimited with a balance",
                credits(json!(true), json!(true), json!("3")),
                "sufficient",
            ),
            (
                "unlimited with a malformed balance",
                credits(json!(true), json!(true), json!("n/a")),
                "sufficient",
            ),
            (
                "unlimited without has_credits",
                credits(json!(false), json!(true), json!(null)),
                "unknown",
            ),
            (
                "presence without a balance",
                credits(json!(true), json!(false), json!(null)),
                "unknown",
            ),
            (
                "presence, empty balance",
                credits(json!(true), json!(false), json!("")),
                "unknown",
            ),
            (
                "presence, malformed balance",
                credits(json!(true), json!(false), json!("lots")),
                "unknown",
            ),
            (
                "presence, NaN",
                credits(json!(true), json!(false), json!("NaN")),
                "unknown",
            ),
            (
                "presence, inf",
                credits(json!(true), json!(false), json!("inf")),
                "unknown",
            ),
            (
                "presence, infinity",
                credits(json!(true), json!(false), json!("-Infinity")),
                "unknown",
            ),
            (
                "presence, exponent",
                credits(json!(true), json!(false), json!("1e9")),
                "unknown",
            ),
            (
                "presence, hex",
                credits(json!(true), json!(false), json!("0x10")),
                "unknown",
            ),
            (
                "presence, fraction only",
                credits(json!(true), json!(false), json!(".5")),
                "unknown",
            ),
            (
                "presence, boolean balance",
                credits(json!(true), json!(false), json!(true)),
                "unknown",
            ),
            (
                "presence, object balance",
                credits(json!(true), json!(false), json!({"v":5})),
                "unknown",
            ),
            (
                "flag not boolean",
                seen(json!({"has_credits":"yes","unlimited":false,"balance":"9"})),
                "unknown",
            ),
            (
                "unlimited not boolean",
                seen(json!({"has_credits":true,"unlimited":1,"balance":"9"})),
                "unknown",
            ),
            ("missing flags", seen(json!({"balance":"9"})), "unknown"),
            ("null credits", seen(json!(null)), "unknown"),
            (
                "no credits object",
                json!({"primary":{"used":100.0}}),
                "unknown",
            ),
        ];
        for (name, observation, state) in table {
            assert_eq!(credit_state(&observation), state, "{name}");
            assert_eq!(
                credits_in(&observation).is_some_and(Credits::covers_unbounded),
                state == "sufficient",
                "{name}"
            );
        }
    }
    /// A credit observation carries no time of its own and a timestamp in the
    /// object changes nothing: only the provider's flags decide.
    #[test]
    fn a_credit_observation_time_decides_nothing() {
        let credits = |extra: Value| {
            let mut k = json!({"has_credits":true,"unlimited":true});
            k.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"credits":k})
        };
        for extra in [
            json!({}),
            json!({"observed_at": 1_794_477_600.0}),
            json!({"observed_at": -5.0}),
        ] {
            let c = credits_in(&credits(extra)).unwrap();
            assert_eq!(c.kind, CreditKind::Unlimited);
            assert!(c.covers_unbounded());
        }
    }
    /// A positive purchased balance covers the work, whatever its size, and is
    /// reported as its own basis; the unlimited signal keeps its basis.
    #[test]
    fn a_positive_purchased_balance_covers_the_work_and_names_its_basis() {
        for balance in [
            "0.000001",
            "1",
            "1.0",
            "15",
            "1000",
            "42809.5",
            "1000000000",
        ] {
            let c = credits_in(&seen(
                json!({"has_credits":true,"unlimited":false,"balance":balance}),
            ))
            .unwrap();
            assert_eq!(c.kind, CreditKind::Balance, "{balance}");
            assert!(c.covers_unbounded(), "{balance}");
            assert_eq!(
                super::credit_basis(&seen(
                    json!({"has_credits":true,"unlimited":false,"balance":balance})
                )),
                "balance"
            );
        }
        assert_eq!(
            super::credit_basis(&seen(
                json!({"has_credits":true,"unlimited":true,"balance":null})
            )),
            "unlimited"
        );
        // A spent balance does not cover: the provider reports no credits.
        for spent in [
            json!({"has_credits":false,"unlimited":false,"balance":"0"}),
            json!({"has_credits":true,"unlimited":false,"balance":"0"}),
            json!({"has_credits":true,"unlimited":false,"balance":"-1"}),
        ] {
            let observation = seen(spent.clone());
            assert!(
                !credits_in(&observation).is_some_and(Credits::covers_unbounded),
                "{spent}"
            );
        }
    }
    #[test]
    fn credit_balance_reads_only_finite_plain_decimals() {
        assert_eq!(credit_balance(&json!("12.50")), Some(12.5));
        assert_eq!(credit_balance(&json!(0)), Some(0.0));
        for bad in [
            json!(null),
            json!(""),
            json!("-"),
            json!("1."),
            json!("1,5"),
            json!("1 000"),
            json!([1]),
        ] {
            assert_eq!(credit_balance(&bad), None, "{bad}");
        }
    }
}

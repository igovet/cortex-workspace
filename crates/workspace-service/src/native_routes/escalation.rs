//! Adaptive escalation of an Auto coordinator: the runtime's decision on a request
//! to move the coordinator to a more capable route.
//!
//! The coordinator (or a runtime trigger) only *asks*. The decision is pure and
//! deterministic over the same selectable `(model, effort)` pairs the first
//! resolution used, so every owner rule still applies first: the coordinator
//! list and its effort ranges, availability, and quota (an exhausted provider is
//! never a target; a provider whose plan is at 100% but has sufficient observed
//! credits is not exhausted, see `RouteResolver::usage_state`). The cost-aware
//! rule applies unchanged: the cheapest pair whose capability covers the raised
//! requirement, with the flagship guard.
//!
//! Capability is the scale of `auto_policy` (`POINTS[class] + RANK[effort]`).
//! An escalation always raises it strictly; an availability fallback keeps it.
use super::{auto_policy as auto, RouteResolver};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};

/// Capability-raising route changes a task may take (availability fallbacks are
/// not counted: they keep the requirement).
pub const MAX_CHANGES: usize = 2;

/// What an escalation asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The same model at a higher effort.
    Effort,
    /// A different, more capable model; the running model is not considered.
    Model,
    /// A named tier (index into `auto::TIERS`) at its natural effort.
    Tier(usize),
    /// A runtime trigger: a higher effort of the same model when that suffices,
    /// else the cheapest more capable pair.
    Step,
    /// The running route is no longer selectable: the cheapest pair that keeps
    /// the recorded requirement.
    Availability,
}

impl Kind {
    pub fn parse(kind: &str, tier: Option<&str>) -> Option<Self> {
        Some(match kind {
            "effort" => Self::Effort,
            "model" => Self::Model,
            "tier" => Self::Tier(auto::tier_index(tier?).filter(|t| *t >= 1)?),
            "step" => Self::Step,
            "availability" => Self::Availability,
            _ => return None,
        })
    }
}

/// The inputs of one decision, other than the selectable pairs.
#[derive(Clone, Debug)]
pub struct Ask {
    pub kind: Kind,
    pub strategy: auto::Strategy,
    /// Index (into the selectable choices) of the route running now; `None` when
    /// it is no longer selectable.
    pub current: Option<usize>,
    /// The requirement recorded with the running route.
    pub required: Option<u32>,
    pub base_tier: usize,
    pub composite: f64,
    /// How many evidence references the request carried.
    pub evidence: usize,
    /// Capability-raising route changes the task already took.
    pub prior_changes: usize,
}

#[derive(Clone, Debug)]
pub struct Decision {
    /// Index into the selectable choices.
    pub index: usize,
    /// `effort | model | availability`: what actually changes.
    pub kind: &'static str,
    pub selection: auto::Selection,
    pub target: auto::Target,
    /// Capability of the route that was running (0 when it was not selectable).
    pub from_capability: u32,
}

/// Decide one escalation. `Err` is a refusal code.
pub fn decide(
    choices: &[auto::Choice],
    blocked: &[auto::Choice],
    ask: &Ask,
) -> Result<Decision, &'static str> {
    let availability = ask.kind == Kind::Availability;
    if !availability {
        if ask.prior_changes >= MAX_CHANGES {
            return Err("limit_reached");
        }
        let flagship = matches!(ask.kind, Kind::Tier(t) if t >= 3);
        let repeated = ask.prior_changes >= 1 && matches!(ask.kind, Kind::Model | Kind::Tier(_));
        if (flagship || repeated) && ask.evidence == 0 {
            return Err("evidence_missing");
        }
    }
    let current = ask.current.and_then(|i| choices.get(i));
    if !availability && current.is_none() {
        return Err("route_unavailable");
    }
    // A route that is still selectable is never replaced for availability.
    if availability && current.is_some() {
        return Err("route_available");
    }
    let from = current.map_or(0, auto::Choice::capability);
    let wanted = match ask.kind {
        Kind::Availability => ask.required.unwrap_or(from),
        Kind::Tier(tier) => auto::tier_required(tier),
        _ => ask.required.unwrap_or(from).max(from) + 1,
    };
    if matches!(ask.kind, Kind::Tier(_)) && wanted <= from {
        return Err("not_an_escalation");
    }
    let group = current.map(|c| c.group);
    let target = auto::escalated_target(ask.base_tier, ask.composite, wanted);
    // Hard filter, applied before anything is ranked: an escalation must reach the
    // requirement and strictly raise capability; an availability fallback keeps the
    // requirement unchanged (a weaker route never silently takes over). The floor is
    // the nominal capability, so local routing history (which may promote a pair one
    // point short) only orders the pairs that passed it and can neither hide an
    // adequate pair nor select an inadequate one.
    let floor = if availability {
        wanted
    } else {
        wanted.max(from + 1)
    };
    let pick = |keep: &dyn Fn(&auto::Choice) -> bool| -> Option<(usize, auto::Selection)> {
        let indexes: Vec<usize> = (0..choices.len()).filter(|i| keep(&choices[*i])).collect();
        let pool: Vec<auto::Choice> = indexes.iter().map(|i| choices[*i].clone()).collect();
        let constraints = auto::Constraints {
            min_capability: floor,
            ..Default::default()
        };
        let selection = auto::select(&pool, &target, ask.strategy, constraints)?;
        debug_assert!(selection.capability >= floor);
        Some((indexes[selection.index], selection))
    };
    let same = |c: &auto::Choice| Some(c.group) == group;
    let other = |c: &auto::Choice| Some(c.group) != group;
    let found = match ask.kind {
        Kind::Effort => pick(&same),
        Kind::Model => pick(&other),
        Kind::Step => pick(&same).or_else(|| pick(&|_| true)),
        Kind::Tier(_) | Kind::Availability => pick(&|_| true),
    };
    let Some((index, selection)) = found else {
        let best = choices
            .iter()
            .map(auto::Choice::capability)
            .max()
            .unwrap_or(0);
        return Err(if availability && !choices.is_empty() {
            "no_adequate_fallback"
        } else if choices.is_empty() {
            if blocked.is_empty() {
                "no_sufficient_route"
            } else {
                "quota_exhausted_for_target"
            }
        } else if ask.kind == Kind::Effort || (ask.kind == Kind::Step && best <= from) {
            "already_at_ceiling"
        } else if blocked.iter().any(|b| b.capability() >= wanted) {
            "quota_exhausted_for_target"
        } else {
            "no_sufficient_route"
        });
    };
    let kind = if availability {
        "availability"
    } else if Some(choices[index].group) == group {
        "effort"
    } else {
        "model"
    };
    Ok(Decision {
        index,
        kind,
        selection,
        target,
        from_capability: from,
    })
}

impl RouteResolver {
    /// The decision on one escalation request. `ask` is
    /// `{resolution, kind, target_tier?, evidence, prior_changes, trigger?, requested_by}`
    /// where `resolution` is the resolution record of the route running now
    /// (`auto_policy::resolution`). Optional current facts the caller reads at
    /// the moment of deciding take precedence over the (older) resolution:
    /// `strategy` and `adaptive` (the task's current settings), `route_id` (the
    /// exact route, so the same model on another account is another route) and
    /// `holds` (the retained availability holds). The reply is `{accepted: false, code}` or
    /// `{accepted: true, kind, pin, from, to, capability}`; the pin carries the
    /// new resolution (source `escalation`, or `availability`).
    pub(crate) fn coordinator_escalation(&self, ask: &Value) -> CoreResult<Value> {
        let res = &ask["resolution"];
        if !res.is_object() {
            return Ok(json!({"accepted":false,"code":"owner_pinned_route"}));
        }
        let Some(kind) = ask["kind"]
            .as_str()
            .and_then(|k| Kind::parse(k, ask["target_tier"].as_str()))
        else {
            return Err(CoreError::Refused("invalid_arguments"));
        };
        let strategy = ask["strategy"]
            .as_str()
            .or_else(|| res["strategy"].as_str())
            .and_then(auto::Strategy::parse)
            .unwrap_or_default();
        let adaptive = ask["adaptive"]
            .as_bool()
            .or_else(|| res["adaptive_escalation"].as_bool())
            .unwrap_or(true);
        let classification = auto::Classification::from_json(&res["classification"])
            .unwrap_or_else(|| auto::Classification::fallback("classifier_invalid"));
        let holds = cortex_core::routing::Evidence {
            unavailable: ask["holds"].as_array().cloned().unwrap_or_default(),
            ..Default::default()
        };
        let pool = self.coordinator_pairs(&classification.intent, Some(&holds))?;
        let running = &res["selection"];
        // The running route is the exact route (and account) the task is pinned to:
        // the same model on another account is a different route. Without a route
        // id (an older record) the model and effort identify it.
        let route_id = ask["route_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|id| self.current_route_id(id));
        let current = pool.pairs.iter().position(|(c, effort)| {
            running["effort"].as_str() == *effort
                && match &route_id {
                    Some(id) => c.route_id() == id.as_str(),
                    None => {
                        running["engine"].as_str() == Some(c.engine())
                            && running["model"].as_str() == Some(c.model())
                    }
                }
        });
        let prior = ask["prior_changes"].as_u64().unwrap_or(0) as usize;
        let decision = decide(
            &pool.choices,
            &pool.blocked,
            &Ask {
                kind,
                strategy,
                current,
                // An availability fallback keeps the capability the running pair was
                // chosen to meet (after the strategy margin); others raise the recorded need.
                required: (if kind == Kind::Availability {
                    running["required"].as_u64()
                } else {
                    None
                })
                .or_else(|| res["difficulty"]["required_capability"].as_u64())
                .map(|r| r as u32),
                base_tier: res["difficulty"]["tier"]
                    .as_str()
                    .and_then(auto::tier_index)
                    .unwrap_or(1),
                composite: res["difficulty"]["composite"].as_f64().unwrap_or(0.0),
                evidence: ask["evidence"].as_u64().unwrap_or(0) as usize,
                prior_changes: prior,
            },
        );
        let decision = match decision {
            Ok(decision) => decision,
            Err(code) => return Ok(json!({"accepted":false,"code":code})),
        };
        let (c, effort) = pool.pairs[decision.index];
        let choice = &pool.choices[decision.index];
        let chosen = auto::Chosen {
            engine: c.engine(),
            model: c.model(),
            effort,
            class: choice.class,
            used_percent: choice.shown_percent(),
            credit_covered: choice.shown_covered,
        };
        let source = if decision.kind == "availability" {
            "availability"
        } else {
            "escalation"
        };
        let mut resolution = auto::resolution(
            source,
            strategy,
            adaptive,
            &classification,
            &decision.target,
            Some((&decision.selection, &chosen)),
        );
        let from = json!({"engine":running["engine"],"model":running["model"],
            "effort":running["effort"]});
        resolution["escalation"] = json!({
            "kind": decision.kind,
            "requested_by": ask["requested_by"],
            "trigger": ask["trigger"],
            "n": prior + usize::from(decision.kind != "availability"),
            "from": from,
        });
        let parameters = effort.map_or_else(|| json!({}), |e| json!({"thought_level":e}));
        Ok(json!({
            "accepted": true,
            "kind": decision.kind,
            "pin": {"route_id":c.route_id(),"parameters":parameters,"resolution":resolution},
            "from": from,
            "to": {"engine":c.engine(),"model":c.model(),"connection":c.connection_id(),
                "effort":effort},
            "capability": {"from":decision.from_capability,"to":decision.selection.capability},
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auto::Choice;

    const LIGHT: usize = 0;
    const STANDARD: usize = 1;
    const DEEP: usize = 2;
    const FLAGSHIP: usize = 3;

    /// The preset: Sol/Sonnet in deep high-xhigh, standard medium-high, light
    /// medium; Astra/Opus in flagship low-xhigh. Groups: sol 0, sonnet 1, astra 2,
    /// opus 3. `choices[i]` is the pair `(group, effort)` listed by `names`.
    fn preset(skip: &[usize]) -> (Vec<Choice>, Vec<Choice>) {
        let mut choices = Vec::new();
        let mut blocked = Vec::new();
        let cheap = [(DEEP, 2, 3), (STANDARD, 1, 2), (LIGHT, 1, 1)];
        let top = [(FLAGSHIP, 0, 3)];
        for (group, ranges) in [
            (0, &cheap[..]),
            (1, &cheap[..]),
            (2, &top[..]),
            (3, &top[..]),
        ] {
            let placements: Vec<(usize, Vec<usize>)> = ranges
                .iter()
                .map(|(t, lo, hi)| (*t, (*lo..=*hi).collect()))
                .collect();
            for effort in 0..=3 {
                if let Some(class) = auto::class_of(&placements, effort) {
                    let choice = Choice {
                        group,
                        class,
                        effort,
                        used: Some(10.0),
                        shown: None,
                        covered: false,
                        shown_covered: false,
                        position: group,
                        cost: None,
                        history: None,
                        pace: 0,
                    };
                    if skip.contains(&group) {
                        blocked.push(choice);
                    } else {
                        choices.push(choice);
                    }
                }
            }
        }
        (choices, blocked)
    }
    /// The same model on two accounts, each offering high and xhigh at Deep.
    fn two_accounts() -> RouteResolver {
        use super::super::{Candidate, RouteEnvironment};
        let account = |id: &str, route: &str| Candidate {
            connection: json!({"id":id,"credential_ref":{"kind":"engine_native_dir"}}),
            entry: json!({"route":{"id":route,"engine":"codex-acp","model":"sol",
                "supported_parameters":[["thought_level","high"],["thought_level","xhigh"]]}}),
        };
        RouteResolver {
            history: Default::default(),
            environment: RouteEnvironment {
                home: "/nonexistent".into(),
                config: "/nonexistent".into(),
                state: "/nonexistent".into(),
                routing_override: None,
            },
            rules: json!({"enabled":{"codex-acp":["sol"]},
                "coordinator_models":[{"engine":"codex-acp","model":"sol",
                    "tiers":{"deep":{"min":"high","max":"xhigh"}}}]}),
            defaults: json!({}),
            candidates: vec![account("cn_a", "xr_a"), account("cn_b", "xr_b")],
            availability: Default::default(),
            clock: None,
        }
    }
    fn availability_ask(required: u64, holds: Value) -> Value {
        let classification = auto::Classification::declared("high").to_json();
        json!({"kind":"availability","route_id":"xr_a","holds":holds,"prior_changes":0,
            "requested_by":"runtime","trigger":"availability","evidence":0,
            "resolution":{"strategy":"balanced","adaptive_escalation":true,
                "classification":classification,
                "difficulty":{"tier":"deep","composite":2.0,"required_capability":required},
                "selection":{"engine":"codex-acp","model":"sol","effort":"high","required":required}}})
    }
    fn hold(connection: &str, reason: &str) -> Value {
        json!({"connection_id":connection,"model":null,"reason":reason,
            "expires_at":"2999-01-01T00:00:00Z"})
    }

    #[test]
    fn availability_compares_the_exact_route_so_the_same_model_on_another_account_takes_over() {
        let resolver = two_accounts();
        // Both accounts serve: the running account is still selectable, nothing moves.
        let reply = resolver
            .coordinator_escalation(&availability_ask(6, json!([])))
            .unwrap();
        assert_eq!(
            (reply["accepted"].as_bool(), reply["code"].as_str()),
            (Some(false), Some("route_available"))
        );
        // A non-quota hold (authentication) applies to the running account only: the
        // same model and effort on the other account is a different route.
        let held = json!([hold("cn_a", "engine_authentication_required")]);
        let reply = resolver
            .coordinator_escalation(&availability_ask(6, held))
            .unwrap();
        assert_eq!(reply["accepted"], true, "{reply}");
        assert_eq!(reply["kind"], "availability");
        assert_eq!(reply["pin"]["route_id"], "xr_b");
        assert_eq!(reply["to"]["effort"], "high");
    }

    #[test]
    fn an_availability_fallback_must_meet_the_unchanged_requirement() {
        let resolver = two_accounts();
        let held = json!([hold("cn_a", "engine_authentication_required")]);
        // The requirement (Frontier high, 8) is beyond everything that is left (Deep
        // xhigh, 7): no weaker route silently takes over.
        let reply = resolver
            .coordinator_escalation(&availability_ask(8, held.clone()))
            .unwrap();
        assert_eq!(
            (reply["accepted"].as_bool(), reply["code"].as_str()),
            (Some(false), Some("no_adequate_fallback"))
        );
        // Every account held: nothing is selectable at all.
        let both = json!([
            hold("cn_a", "engine_authentication_required"),
            hold("cn_b", "provider_outage")
        ]);
        let reply = resolver
            .coordinator_escalation(&availability_ask(6, both))
            .unwrap();
        assert_eq!(reply["accepted"], false);
        assert_ne!(reply["code"], "route_available");
    }

    #[test]
    fn at_the_pure_level_availability_requires_the_requirement() {
        let (choices, blocked) = preset(&[0, 1]);
        let mut a = ask(Kind::Availability, None, Some(8));
        a.base_tier = DEEP;
        // Only the flagships are left: 8 is met by Astra high.
        let d = decide(&choices, &blocked, &a).unwrap();
        assert!(d.selection.capability >= 8);
        let (choices, blocked) = preset(&[2, 3]);
        assert_eq!(
            decide(&choices, &blocked, &a).unwrap_err(),
            "no_adequate_fallback"
        );
    }

    fn at(choices: &[Choice], group: usize, effort: usize) -> usize {
        choices
            .iter()
            .position(|c| c.group == group && c.effort == effort)
            .unwrap()
    }
    fn ask(kind: Kind, current: Option<usize>, required: Option<u32>) -> Ask {
        Ask {
            kind,
            strategy: auto::Strategy::Balanced,
            current,
            required,
            base_tier: DEEP,
            composite: 2.0,
            evidence: 1,
            prior_changes: 0,
        }
    }

    #[test]
    fn an_effort_request_raises_the_same_model_one_step() {
        let (choices, blocked) = preset(&[]);
        let sol_high = at(&choices, 0, 2);
        let d = decide(
            &choices,
            &blocked,
            &ask(Kind::Effort, Some(sol_high), Some(6)),
        )
        .unwrap();
        assert_eq!(d.kind, "effort");
        assert_eq!(choices[d.index].group, 0);
        assert_eq!(choices[d.index].effort, 3);
        assert_eq!(d.from_capability, 6);
        assert_eq!(d.selection.capability, 7);
        // The displayed target reads Deep at xhigh, not a flagship.
        assert_eq!(d.target.tier_name(), "deep");
        assert_eq!(d.target.effort_name(), "xhigh");
    }

    #[test]
    fn a_model_request_prefers_the_cheapest_more_capable_pair_not_a_flagship_by_default() {
        let (choices, blocked) = preset(&[]);
        // Sol at medium (3): any pair above 3 qualifies; Sonnet at high (6) is
        // the cheapest model change, never an Astra pair.
        let sol_medium = at(&choices, 0, 1);
        let d = decide(
            &choices,
            &blocked,
            &ask(Kind::Model, Some(sol_medium), Some(3)),
        )
        .unwrap();
        assert_eq!(d.kind, "model");
        assert_eq!(choices[d.index].group, 1);
        assert_eq!(choices[d.index].class, DEEP);
        assert_eq!(d.selection.guard, "excluded");
    }

    #[test]
    fn a_flagship_is_reached_only_when_the_requirement_needs_it() {
        let (choices, blocked) = preset(&[]);
        let sol_xhigh = at(&choices, 0, 3);
        // Deep xhigh (7) is the most the cheap models offer: Frontier (8) needs a flagship.
        let d = decide(
            &choices,
            &blocked,
            &ask(Kind::Tier(FLAGSHIP), Some(sol_xhigh), Some(7)),
        )
        .unwrap();
        assert_eq!(d.kind, "model");
        assert_eq!(choices[d.index].class, FLAGSHIP);
        assert_eq!(d.selection.guard, "needs_flagship");
        // A request for the flagship tier without evidence is refused.
        let mut bare = ask(Kind::Tier(FLAGSHIP), Some(sol_xhigh), Some(7));
        bare.evidence = 0;
        assert_eq!(
            decide(&choices, &blocked, &bare).unwrap_err(),
            "evidence_missing"
        );
    }

    #[test]
    fn a_tier_request_that_is_no_raise_is_refused() {
        let (choices, blocked) = preset(&[]);
        let sol_xhigh = at(&choices, 0, 3);
        let r = decide(
            &choices,
            &blocked,
            &ask(Kind::Tier(DEEP), Some(sol_xhigh), Some(7)),
        );
        assert_eq!(r.unwrap_err(), "not_an_escalation");
    }

    #[test]
    fn the_strongest_pair_cannot_be_raised_further() {
        let (choices, blocked) = preset(&[]);
        let astra_xhigh = at(&choices, 2, 3);
        for kind in [Kind::Effort, Kind::Step] {
            let r = decide(&choices, &blocked, &ask(kind, Some(astra_xhigh), Some(9)));
            assert_eq!(r.unwrap_err(), "already_at_ceiling", "{kind:?}");
        }
        let r = decide(
            &choices,
            &blocked,
            &ask(Kind::Model, Some(astra_xhigh), Some(9)),
        );
        assert_eq!(r.unwrap_err(), "no_sufficient_route");
    }

    #[test]
    fn an_exhausted_flagship_is_named_as_the_quota_reason() {
        // Both flagship providers are exhausted; the cheap models are all that is left.
        let (choices, blocked) = preset(&[2, 3]);
        let sol_xhigh = at(&choices, 0, 3);
        let r = decide(
            &choices,
            &blocked,
            &ask(Kind::Tier(FLAGSHIP), Some(sol_xhigh), Some(7)),
        );
        assert_eq!(r.unwrap_err(), "quota_exhausted_for_target");
    }

    #[test]
    fn a_runtime_step_raises_effort_before_changing_the_model() {
        let (choices, blocked) = preset(&[]);
        let sonnet_high = at(&choices, 1, 2);
        let d = decide(
            &choices,
            &blocked,
            &ask(Kind::Step, Some(sonnet_high), Some(6)),
        )
        .unwrap();
        assert_eq!(
            (d.kind, choices[d.index].group, choices[d.index].effort),
            ("effort", 1, 3)
        );
        // At the model's own ceiling the step moves to the cheapest pair above it:
        // Astra at medium (7) is not above Sonnet xhigh (7), so Astra at high (8).
        let sonnet_xhigh = at(&choices, 1, 3);
        let d = decide(
            &choices,
            &blocked,
            &ask(Kind::Step, Some(sonnet_xhigh), Some(7)),
        )
        .unwrap();
        assert_eq!(d.kind, "model");
        assert_eq!(choices[d.index].class, FLAGSHIP);
        assert_eq!(d.selection.capability, 8);
    }

    #[test]
    fn the_number_of_route_changes_is_bounded_and_repeats_need_evidence() {
        let (choices, blocked) = preset(&[]);
        let sol_high = at(&choices, 0, 2);
        let mut third = ask(Kind::Effort, Some(sol_high), Some(6));
        third.prior_changes = MAX_CHANGES;
        assert_eq!(
            decide(&choices, &blocked, &third).unwrap_err(),
            "limit_reached"
        );
        let mut repeat = ask(Kind::Model, Some(sol_high), Some(6));
        repeat.prior_changes = 1;
        repeat.evidence = 0;
        assert_eq!(
            decide(&choices, &blocked, &repeat).unwrap_err(),
            "evidence_missing"
        );
    }

    #[test]
    fn an_availability_fallback_keeps_the_requirement() {
        // Sol (the running model) became unavailable: the requirement stays 6.
        let (choices, blocked) = preset(&[0]);
        let d = decide(&choices, &blocked, &ask(Kind::Availability, None, Some(6))).unwrap();
        assert_eq!(d.kind, "availability");
        assert_eq!((choices[d.index].group, choices[d.index].effort), (1, 2));
        assert_eq!(d.selection.capability, 6);
        // It never raises the requirement or the tier by itself.
        assert_eq!(d.target.required, 6);
        // An escalation of an unavailable route is refused instead.
        let r = decide(&choices, &blocked, &ask(Kind::Effort, None, Some(6)));
        assert_eq!(r.unwrap_err(), "route_unavailable");
        // A route that is still selectable is never moved for availability.
        let (all, none) = preset(&[]);
        let sol_high = at(&all, 0, 2);
        let r = decide(
            &all,
            &none,
            &ask(Kind::Availability, Some(sol_high), Some(6)),
        );
        assert_eq!(r.unwrap_err(), "route_available");
    }

    #[test]
    fn quality_keeps_a_margin_but_still_counts_the_unmargined_requirement() {
        let (choices, blocked) = preset(&[]);
        let sol_high = at(&choices, 0, 2);
        let mut quality = ask(Kind::Effort, Some(sol_high), Some(6));
        quality.strategy = auto::Strategy::Quality;
        let d = decide(&choices, &blocked, &quality).unwrap();
        assert_eq!(choices[d.index].effort, 3);
    }

    fn pair(
        group: usize,
        class: usize,
        effort: usize,
        history: Option<auto::HistoryStat>,
    ) -> Choice {
        Choice {
            group,
            class,
            effort,
            used: Some(10.0),
            shown: None,
            covered: false,
            shown_covered: false,
            position: group,
            cost: None,
            history,
            pace: 0,
        }
    }
    /// A pair the project's own history has reliably seen succeed (promotable).
    fn proven() -> Option<auto::HistoryStat> {
        Some(auto::HistoryStat {
            n_eff: 30.0,
            p_ok: 0.95,
        })
    }

    #[test]
    fn history_never_ranks_a_pair_below_the_requirement_above_an_adequate_one() {
        // Requirement 5. Standard/high (2 + 2 = 4) has reliably succeeded, so history
        // may promote it to 5 and rank it first; Deep/medium (4 + 1 = 5) is the
        // adequate pair. The nominal floor filters before history orders.
        let choices = vec![pair(0, STANDARD, 2, proven()), pair(1, DEEP, 1, None)];
        let d = decide(&choices, &[], &ask(Kind::Availability, None, Some(5))).unwrap();
        assert_eq!((choices[d.index].group, d.selection.capability), (1, 5));
        // The same holds for an escalation that has the Standard pair available.
        let running = pair(2, STANDARD, 1, None);
        let mut with_running = choices.clone();
        with_running.push(running);
        let current = with_running.len() - 1;
        let d = decide(&with_running, &[], &ask(Kind::Step, Some(current), Some(4))).unwrap();
        assert_eq!(
            (with_running[d.index].group, d.selection.capability),
            (1, 5)
        );
    }

    #[test]
    fn history_cannot_hide_a_real_effort_increase_of_the_same_model() {
        // One model at Standard medium..xhigh (3, 4, 5), running at medium. The
        // requirement becomes 5; high (4) is promoted by history but is not 5, and
        // xhigh (5) is the real increase.
        let choices = vec![
            pair(0, STANDARD, 1, None),
            pair(0, STANDARD, 2, proven()),
            pair(0, STANDARD, 3, None),
        ];
        let d = decide(&choices, &[], &ask(Kind::Effort, Some(0), Some(4))).unwrap();
        assert_eq!(
            (d.kind, choices[d.index].effort, d.selection.capability),
            ("effort", 3, 5)
        );
    }

    #[test]
    fn every_decision_reaches_its_requirement_or_no_pair_could() {
        use auto::{HistoryStat, Strategy};
        let histories = [
            None,
            Some(HistoryStat {
                n_eff: 30.0,
                p_ok: 0.95,
            }),
            Some(HistoryStat {
                n_eff: 30.0,
                p_ok: 0.3,
            }),
        ];
        let kinds = [
            Kind::Effort,
            Kind::Model,
            Kind::Step,
            Kind::Tier(DEEP),
            Kind::Tier(FLAGSHIP),
            Kind::Availability,
        ];
        for history in histories {
            for skip in [&[][..], &[0][..], &[2, 3][..]] {
                let (mut choices, blocked) = preset(skip);
                for c in choices.iter_mut().filter(|c| c.class != FLAGSHIP) {
                    c.history = history;
                }
                for kind in kinds {
                    for strategy in [Strategy::Fast, Strategy::Balanced, Strategy::Quality] {
                        for required in 1..=9u32 {
                            let currents: Vec<Option<usize>> = if kind == Kind::Availability {
                                vec![None]
                            } else {
                                (0..choices.len()).map(Some).collect()
                            };
                            for current in currents {
                                let mut a = ask(kind, current, Some(required));
                                a.strategy = strategy;
                                let from = current.map_or(0, |i| choices[i].capability());
                                let wanted = match kind {
                                    Kind::Availability => required,
                                    Kind::Tier(t) => auto::tier_required(t),
                                    _ => required.max(from) + 1,
                                };
                                let floor = if kind == Kind::Availability {
                                    wanted
                                } else {
                                    wanted.max(from + 1)
                                };
                                let group = current.map(|i| choices[i].group);
                                let reachable = choices.iter().any(|c| {
                                    c.capability() >= floor
                                        && match kind {
                                            Kind::Effort => Some(c.group) == group,
                                            Kind::Model => Some(c.group) != group,
                                            _ => true,
                                        }
                                });
                                let label = format!("{kind:?} {strategy:?} req {required} cur {current:?} {history:?}");
                                match decide(&choices, &blocked, &a) {
                                    Ok(d) => assert!(d.selection.capability >= floor, "{label}"),
                                    // A refusal that names a missing pair is true only when
                                    // no pair could reach the floor.
                                    Err(
                                        "no_adequate_fallback"
                                        | "already_at_ceiling"
                                        | "no_sufficient_route"
                                        | "quota_exhausted_for_target",
                                    ) => {
                                        let step_any = kind == Kind::Step
                                            && choices.iter().any(|c| c.capability() >= floor);
                                        assert!(!reachable && !step_any, "{label}");
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn kinds_parse_from_the_tool_vocabulary() {
        assert_eq!(Kind::parse("effort", None), Some(Kind::Effort));
        assert_eq!(Kind::parse("model", None), Some(Kind::Model));
        assert_eq!(
            Kind::parse("tier", Some("flagship")),
            Some(Kind::Tier(FLAGSHIP))
        );
        assert_eq!(Kind::parse("tier", Some("deep")), Some(Kind::Tier(DEEP)));
        // A tier request needs a tier above Light, and an unknown name is refused.
        assert_eq!(Kind::parse("tier", None), None);
        assert_eq!(Kind::parse("tier", Some("light")), None);
        assert_eq!(Kind::parse("tier", Some("huge")), None);
        assert_eq!(Kind::parse("other", None), None);
    }
}

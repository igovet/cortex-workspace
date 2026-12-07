//! Choose a qualified, enabled native route for one auxiliary model call.
//! An override is exact; Automatic prefers the light Codex Luna route and never
//! promotes to a heavier tier. Plan usage only ranks otherwise eligible routes.
use super::{presentation, Candidate, RouteResolver, SelectedRoute};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const TIER_ORDER: [&str; 4] = ["light", "standard", "deep", "flagship"];
pub const ONE_SHOT_ENGINES: [&str; 3] = ["claude-agent-acp", "codex-acp", "opencode"];
pub(crate) const FILE: &str = "auxiliary-models.json";
const LUNA: &str = "gpt-6-luna";
const HOT: f64 = 95.0;

/// Non-secret diagnostic identity. An unknown usage reading is never zero.
#[derive(Clone, Debug, PartialEq)]
pub struct ShortTextRoute {
    pub engine: String,
    pub model: String,
    pub connection: String,
    pub tier: &'static str,
    pub used: Option<f64>,
    pub reason: &'static str,
}

fn usage_order(used: Option<f64>) -> (u8, u64) {
    match used {
        Some(n) if n < HOT => (0, n.to_bits()),
        None => (1, 0),
        Some(n) => (2, n.to_bits()),
    }
}

fn effort_rank(value: &str) -> (usize, String) {
    match value {
        "none" => (0, value.into()),
        "minimal" => (1, value.into()),
        _ => {
            let (rank, name) = presentation::effort_rank(value);
            (rank + 2, name)
        }
    }
}

fn candidate_efforts(candidate: &Candidate) -> Vec<String> {
    let mut efforts = presentation::efforts(candidate);
    efforts.sort_by_key(|e| effort_rank(e));
    efforts
}

fn matches_effort(efforts: &[String], effort: &Value) -> bool {
    if effort.is_null() {
        efforts.is_empty()
    } else {
        effort
            .as_str()
            .is_some_and(|v| efforts.iter().any(|e| e == v))
    }
}

pub(crate) fn auxiliary_document(bytes: Option<&[u8]>) -> CoreResult<Value> {
    let invalid = |_| CoreError::Refused("invalid_auxiliary_models");
    let overrides = bytes
        .map(serde_json::from_slice)
        .transpose()
        .map_err(invalid)?
        .unwrap_or_else(|| json!({}));
    workspace_protocol::validate("AuxiliaryModelOverrides", &overrides)
        .map_err(|_| CoreError::Refused("invalid_auxiliary_models"))?;
    Ok(overrides)
}

impl RouteResolver {
    pub(crate) fn auxiliary_overrides(&self) -> CoreResult<Value> {
        let bytes = super::read_bytes(&self.environment.config.join("cortex").join(FILE), true)?;
        auxiliary_document(bytes.as_deref())
    }

    /// Every enabled model of a one-shot engine on a native connection, with the
    /// index of the first tier the owner placed it in (`TIER_ORDER.len()` when it
    /// is placed nowhere: an owner choice may still name it, Automatic never does).
    /// `running` also requires the model's working-time window to be open: the
    /// Settings view lists and accepts a model whatever the hour, a job runs only
    /// on one that is open now.
    fn auxiliary_candidates(&self, running: bool) -> impl Iterator<Item = (&Candidate, usize)> {
        self.candidates.iter().filter_map(move |c| {
            if !ONE_SHOT_ENGINES.contains(&c.engine())
                || !self.allowed(c, false)
                || c.connection["credential_ref"]["kind"] != "engine_native_dir"
                || (running && !self.window_open(c))
            {
                return None;
            }
            let placed = self.placed(c);
            let tier = TIER_ORDER
                .iter()
                .position(|t| placed.contains(t))
                .unwrap_or(TIER_ORDER.len());
            Some((c, tier))
        })
    }

    pub(crate) fn accepts_auxiliary_choice(&self, choice: &Value) -> bool {
        self.auxiliary_candidates(false).any(|(c, _)| {
            choice["engine"] == c.engine()
                && choice["model"] == c.model()
                && matches_effort(&candidate_efforts(c), &choice["effort"])
        })
    }

    /// Only choices with an observed candidate. Efforts are merged for the
    /// same engine/model across native accounts; dispatch rechecks the pair.
    pub(crate) fn auxiliary_options(&self) -> Vec<Value> {
        let mut models = BTreeMap::<_, BTreeSet<Option<String>>>::new();
        for (c, _) in self.auxiliary_candidates(false) {
            let options = models.entry((c.engine(), c.model())).or_default();
            let efforts = candidate_efforts(c);
            if efforts.is_empty() {
                options.insert(None);
            } else {
                options.extend(efforts.into_iter().map(Some));
            }
        }
        models
            .into_iter()
            .map(|((engine, model), efforts)| {
                let mut efforts: Vec<_> = efforts.into_iter().collect();
                efforts.sort_by_key(|e| e.as_deref().map(effort_rank));
                json!({"engine":engine,"model":model,"efforts":efforts})
            })
            .collect()
    }

    pub(crate) fn short_text_route(
        &self,
        choice: &Value,
    ) -> Option<(ShortTextRoute, SelectedRoute)> {
        // One selection pass on the cached evidence: it never waits for a provider,
        // not even when the Settings projection asks.
        self.deciding(|| Ok(self.short_text_snapshot(choice)))
            .ok()
            .flatten()
    }

    fn short_text_snapshot(&self, choice: &Value) -> Option<(ShortTextRoute, SelectedRoute)> {
        let automatic = choice.is_null();
        let candidates: Vec<_> = self
            .auxiliary_candidates(true)
            .filter_map(|(c, tier)| {
                let efforts = candidate_efforts(c);
                if automatic {
                    if tier != 0 || self.automatic(c).is_some() {
                        return None;
                    }
                } else if choice["engine"] != c.engine()
                    || choice["model"] != c.model()
                    || !matches_effort(&efforts, &choice["effort"])
                {
                    return None;
                }
                // The real plan usage is reported as observed; the comparison uses the
                // comparable percentage only (a hot window covered by provider credits
                // is not one, and a wholly covered route is not compared, below).
                let view = self.usage_view(c).ok();
                let used = view.and_then(|v| v.raw);
                let ranking = view.and_then(|v| v.ranking);
                let covered = view.is_some_and(|v| v.covered);
                let luna = c.engine() == "codex-acp" && c.model() == LUNA;
                Some((c, tier, (used, ranking, covered), efforts, luna))
            })
            .collect();
        // A credit-covered route takes the neutral usage of the cool routes that can
        // be compared, so it neither wins nor loses on a percentage its credits made
        // irrelevant while the others keep their usage order among themselves.
        let neutral = super::auto_policy::neutral_usage(
            candidates
                .iter()
                .filter(|(_, _, (_, _, covered), _, _)| !covered)
                .filter_map(|(_, _, (_, ranking, _), _, _)| *ranking)
                .filter(|u| *u < HOT),
        );
        let (c, tier, (used, _, _), efforts, luna) =
            candidates
                .into_iter()
                .min_by_key(|(c, _, (_, ranking, covered), efforts, luna)| {
                    let effort = if automatic {
                        efforts.first().map_or(usize::MAX, |e| effort_rank(e).0)
                    } else {
                        0
                    };
                    (
                        !luna,
                        effort,
                        if *covered {
                            neutral.map_or((1, 0), |n| (0, n.to_bits()))
                        } else {
                            usage_order(*ranking)
                        },
                        c.engine(),
                        c.model(),
                        c.connection_id(),
                    )
                })?;
        let effort = if automatic {
            efforts.first().map(String::as_str)
        } else {
            choice["effort"].as_str()
        };
        let parameters = effort.map_or_else(|| json!({}), |e| json!({"thought_level":e}));
        let selected = self.selected(c, parameters, "short_text").ok()?;
        let reason = if !automatic {
            "owner_choice"
        } else if luna {
            "preferred_light_luna"
        } else {
            "light_fallback"
        };
        Some((
            ShortTextRoute {
                engine: c.engine().into(),
                model: c.model().into(),
                connection: c.connection_id().into(),
                tier: TIER_ORDER.get(tier).copied().unwrap_or("unplaced"),
                used,
                reason,
            },
            selected,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_routes::RouteEnvironment;

    pub(crate) fn candidate(engine: &str, model: &str, efforts: &[&str]) -> Candidate {
        let pairs: Vec<_> = efforts.iter().map(|e| ["thought_level", *e]).collect();
        Candidate {
            connection: json!({"id":"cn_000000000001","credential_ref":{"kind":"engine_native_dir"}}),
            entry: json!({"route":{"engine":engine,"model":model,"supported_parameters":pairs}}),
        }
    }

    /// A credit-covered light route is on par with its competitors on plan usage:
    /// it neither beats a cooler one (its real percentage is 100) nor loses to a
    /// hotter or unknown one; equal routes fall to the fixed engine order.
    #[test]
    fn a_credit_covered_light_route_is_not_ranked_on_its_plan_percentage() {
        let base = std::env::temp_dir().join(format!("short-text-credit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let day = base.join("home/sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(base.join("state/cortex/quota")).unwrap();
        // Owner-only, as the reader requires: a readable cache is what makes the
        // competitor's usage known rather than unobserved.
        {
            use std::os::unix::fs::PermissionsExt;
            let private = std::fs::Permissions::from_mode(0o700);
            for dir in ["state/cortex/quota", "state/cortex"] {
                std::fs::set_permissions(base.join(dir), private.clone()).unwrap();
            }
        }
        let rollout = |credits: Value| {
            std::fs::write(
                day.join("rollout.jsonl"),
                json!({"timestamp":"2026-11-12T10:00:00.000Z","payload":{"rate_limits":{
                    "primary":{"used_percent":100.0,"resets_at":4102444800.0},"credits":credits}}})
                .to_string(),
            )
            .unwrap();
        };
        let claude_used = |used: Option<f64>| {
            let file = base.join("state/cortex/quota/cn_000000000002.json");
            match used {
                Some(used) => {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::write(
                        &file,
                        json!({"seven_day":{"used":used,"resets_at":4102444800.0}}).to_string(),
                    )
                    .unwrap();
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                }
                None => {
                    let _ = std::fs::remove_file(file);
                }
            }
        };
        let at = |engine: &str, model: &str, id: &str, path: Option<&std::path::Path>| {
            let mut c = candidate(engine, model, &["low"]);
            c.connection["id"] = json!(id);
            if let Some(path) = path {
                c.connection["credential_ref"]["path"] = json!(path);
            }
            c
        };
        let resolver = RouteResolver {
            history: Default::default(),
            availability: Default::default(),
            clock: None,
            environment: RouteEnvironment {
                home: "/nonexistent".into(),
                config: "/nonexistent".into(),
                state: base.join("state"),
                routing_override: None,
            },
            rules: json!({
                "enabled":{"claude-agent-acp":["haiku"],"codex-acp":["mini"]},
                "models":{
                    "claude-agent-acp":{"tiers":{"haiku":["light"]},"auto":["haiku"]},
                    "codex-acp":{"tiers":{"mini":["light"]},"auto":["mini"]}
                }
            }),
            defaults: json!({}),
            candidates: vec![
                at(
                    "codex-acp",
                    "mini",
                    "cn_000000000001",
                    Some(&base.join("home")),
                ),
                at("claude-agent-acp", "haiku", "cn_000000000002", None),
            ],
        };
        let picked = || resolver.short_text_route(&Value::Null).unwrap().0;
        let covered = json!({"has_credits":true,"unlimited":true,"balance":null});
        let spent = json!({"has_credits":false,"unlimited":false,"balance":"0"});
        // Without credits the exhausted plan is not a candidate at all.
        rollout(spent);
        claude_used(Some(80.0));
        assert_eq!(picked().engine, "claude-agent-acp");
        // With credits the real percentage is still reported, but it decides nothing:
        // a cooler, hotter or unknown competitor changes no outcome.
        rollout(covered);
        for rival in [Some(20.0), Some(80.0), None] {
            claude_used(rival);
            let route = picked();
            assert_eq!(route.engine, "claude-agent-acp", "rival {rival:?}");
        }
        // Without any competitor the covered route is itself usable.
        let only = RouteResolver {
            candidates: vec![at(
                "codex-acp",
                "mini",
                "cn_000000000001",
                Some(&base.join("home")),
            )],
            history: Default::default(),
            availability: Default::default(),
            clock: None,
            environment: RouteEnvironment {
                home: "/nonexistent".into(),
                config: "/nonexistent".into(),
                state: base.join("state"),
                routing_override: None,
            },
            rules: resolver.rules.clone(),
            defaults: json!({}),
        };
        let route = only.short_text_route(&Value::Null).unwrap().0;
        assert_eq!(
            (route.engine.as_str(), route.used),
            ("codex-acp", Some(100.0))
        );
        // Against a hot competitor the covered route wins (it is not hot), whether the
        // provider reports unlimited credits or a positive purchased balance; a spent
        // balance does not, and the 100 % plan ranks behind the 97 % one.
        claude_used(Some(97.0));
        assert_eq!(picked().engine, "codex-acp");
        for balance in ["1", "10.0", "1000000"] {
            rollout(json!({"has_credits":true,"unlimited":false,"balance":balance}));
            assert_eq!(picked().engine, "codex-acp", "balance {balance}");
        }
        for spent in ["0", "-1"] {
            rollout(json!({"has_credits":true,"unlimited":false,"balance":spent}));
            assert_eq!(picked().engine, "claude-agent-acp", "balance {spent}");
        }
        // A covered scope next to another scope's cool window ranks on that window
        // alone, while the reported usage stays the raw maximum.
        let line = |scope: &str, used: f64, credits: Option<Value>| {
            let mut limits = json!({"limit_id":scope,
                "primary":{"used_percent":used,"resets_at":4102444800.0}});
            if let Some(credits) = credits {
                limits["credits"] = credits;
            }
            json!({"timestamp":"2026-11-12T10:00:00.000Z","payload":{"rate_limits":limits}})
                .to_string()
        };
        std::fs::write(
            day.join("rollout.jsonl"),
            [
                line(
                    "codex",
                    100.0,
                    Some(json!({"has_credits":true,"unlimited":true,"balance":null})),
                ),
                line("spark", 50.0, None),
            ]
            .join("\n"),
        )
        .unwrap();
        claude_used(Some(60.0));
        let route = picked();
        assert_eq!(
            (route.engine.as_str(), route.used),
            ("codex-acp", Some(100.0))
        );
        claude_used(Some(40.0));
        assert_eq!(picked().engine, "claude-agent-acp");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn short_text_uses_luna_then_a_light_route_but_never_a_heavier_default() {
        let mut resolver = RouteResolver {
            history: Default::default(),
            availability: Default::default(),
            clock: None,
            environment: RouteEnvironment {
                home: "/nonexistent".into(),
                config: "/nonexistent".into(),
                state: "/nonexistent".into(),
                routing_override: None,
            },
            rules: json!({
                "enabled":{"claude-agent-acp":["haiku","opus","manual"],"codex-acp":[LUNA]},
                "models":{
                    "claude-agent-acp":{"tiers":{"haiku":["light"],"opus":["flagship"],"manual":["light"]},"auto":["haiku","opus"]},
                    "codex-acp":{"tiers":{"gpt-6-luna":["light"]},"auto":[LUNA]}
                }
            }),
            defaults: json!({}),
            candidates: vec![
                candidate("codex-acp", LUNA, &["high", "medium", "minimal"]),
                candidate("claude-agent-acp", "haiku", &["low"]),
                candidate("claude-agent-acp", "manual", &["low"]),
                candidate("claude-agent-acp", "opus", &["low", "high"]),
                candidate("codex-acp", "disabled", &["low"]),
            ],
        };
        let (route, selected) = resolver.short_text_route(&Value::Null).unwrap();
        assert_eq!(
            (route.model.as_str(), route.reason),
            (LUNA, "preferred_light_luna")
        );
        assert_eq!(selected.parameters["thought_level"], "minimal");

        resolver.rules["deny"] = json!([format!("codex-acp/{LUNA}")]);
        let (route, _) = resolver.short_text_route(&Value::Null).unwrap();
        assert_eq!(
            (route.model.as_str(), route.reason),
            ("haiku", "light_fallback")
        );

        let chosen = json!({"engine":"claude-agent-acp","model":"opus","effort":"high"});
        let (route, selected) = resolver.short_text_route(&chosen).unwrap();
        assert_eq!(
            (route.model.as_str(), route.reason),
            ("opus", "owner_choice")
        );
        assert_eq!(selected.parameters["thought_level"], "high");

        resolver.rules["enabled"]["claude-agent-acp"] = json!(["manual", "opus"]);
        assert!(resolver.short_text_route(&Value::Null).is_none());
        assert!(resolver
            .short_text_route(&json!({"engine":"claude-agent-acp","model":"haiku","effort":"low"}))
            .is_none());
        assert!(resolver
            .short_text_route(
                &json!({"engine":"claude-agent-acp","model":"opus","effort":"medium"})
            )
            .is_none());
        let options = resolver.auxiliary_options();
        assert_eq!(
            options,
            vec![
                json!({"engine":"claude-agent-acp","model":"manual","efforts":["low"]}),
                json!({"engine":"claude-agent-acp","model":"opus","efforts":["low","high"]}),
            ]
        );
    }
}

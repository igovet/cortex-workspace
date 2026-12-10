//! Property-style checks of the one selection rule behind every automatic
//! model-and-effort choice: filter (owner policy, availability, the nominal
//! capability floor, the strict increase of an escalation), then rank by observed
//! cost, and take the lowest sufficient pair when cost cannot be compared.
//!
//! Each test generates thousands of pools from a seeded generator (no clock, no
//! dependency, so a failure reproduces from its seed) and asserts a guarantee of
//! the rule, in addition to the per-finding regression tests of the policy and
//! the checkpoint. The worker and reviewer path, which needs a configured
//! resolver, is covered the same way in `tests/native_routes.rs`.
use super::auto_policy::{
    self as auto, Choice, Classification, Constraints, HistoryStat, Origin, Scores, Selection,
    Strategy, Target,
};
use super::escalation::{decide, Ask, Kind};

/// xorshift64*: deterministic and dependency-free.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // A zero state never leaves zero; mix the seed so neighbours differ widely.
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const CASES: u64 = 3000;
const FLAGSHIP: usize = 3;
const DEEP: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pricing {
    /// No pair has an observed cost (cold start).
    None,
    /// Some pairs have one and some do not.
    Partial,
    /// Every pair has one.
    Full,
}

#[derive(Clone, Copy, Debug)]
struct Mode {
    pricing: Pricing,
    /// Plan usage (including hot and credit-covered routes).
    usage: bool,
    /// Local routing history (demoting and promoting stats).
    history: bool,
}

const COLD: Mode = Mode {
    pricing: Pricing::None,
    usage: false,
    history: false,
};

/// A generated pool of selectable pairs: one to four model routes, each placed in
/// one to three tiers with effort ranges that may overlap, exactly as the
/// coordinator resolver builds them (`class_of`: the highest placing tier).
fn pool(rng: &mut Rng, mode: Mode) -> Vec<Choice> {
    let mut out = Vec::new();
    for group in 0..1 + rng.below(4) {
        let mut placements: Vec<(usize, Vec<usize>)> = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let tier = rng.below(4);
            let lo = rng.below(5);
            let hi = lo + rng.below(5 - lo);
            placements.push((tier, (lo..=hi).collect()));
        }
        let used = (mode.usage && rng.chance(70)).then(|| rng.below(101) as f64);
        let covered = used.is_some_and(|u| u >= auto::HOT) && rng.chance(30);
        for effort in 0..5 {
            let Some(class) = auto::class_of(&placements, effort) else {
                continue;
            };
            let priced = match mode.pricing {
                Pricing::None => false,
                Pricing::Partial => rng.chance(70),
                Pricing::Full => true,
            };
            let history = (mode.history && rng.chance(30)).then(|| HistoryStat {
                n_eff: [3.0, 10.0, 30.0][rng.below(3)],
                p_ok: [0.3, 0.55, 0.7, 0.95][rng.below(4)],
            });
            out.push(Choice {
                group,
                class,
                effort,
                used,
                shown: None,
                covered,
                shown_covered: covered,
                position: group,
                cost: priced.then(|| 1.0 + rng.below(90) as f64 / 10.0),
                history,
                pace: 0,
            });
        }
    }
    out
}

fn score(rng: &mut Rng) -> u8 {
    rng.below(5) as u8
}

fn classification(rng: &mut Rng) -> Classification {
    if rng.chance(8) {
        return Classification::fallback("classifier_timeout");
    }
    Classification {
        intent: "implementation".into(),
        scores: Scores {
            reasoning: score(rng),
            scope: score(rng),
            uncertainty: score(rng),
            coordination: score(rng),
            architectural_impact: score(rng),
            regression_risk: score(rng),
            verification: score(rng),
        },
        confidence: [0.3, 0.55, 0.7, 0.9, 0.95][rng.below(5)],
        reason_codes: vec![],
        title: None,
        origin: Origin::Llm,
    }
}

fn strategy(rng: &mut Rng) -> Strategy {
    [Strategy::Fast, Strategy::Balanced, Strategy::Quality][rng.below(3)]
}

/// One generated decision: a pool, a target, a strategy and the user's explicit
/// flagship request.
struct Case {
    choices: Vec<Choice>,
    target: Target,
    strategy: Strategy,
    requested: bool,
    seed: u64,
}

fn cases(mode: Mode, f: &mut dyn FnMut(&Case)) {
    for seed in 0..CASES {
        let mut rng = Rng::new(seed ^ (mode.pricing as u64) << 40);
        let choices = pool(&mut rng, mode);
        if choices.is_empty() {
            continue;
        }
        let strategy = strategy(&mut rng);
        let classification = classification(&mut rng);
        let target = auto::target(&classification, strategy, rng.chance(80));
        let requested = rng.chance(10);
        f(&Case {
            choices,
            target,
            strategy,
            requested,
            seed,
        });
    }
}

fn run(case: &Case, strategy: Strategy) -> Selection {
    auto::select(
        &case.choices,
        &case.target,
        strategy,
        Constraints {
            flagship_requested: case.requested,
            ..Default::default()
        },
    )
    .unwrap_or_else(|| panic!("a non-empty pool always selects (seed {})", case.seed))
}

fn best(choices: &[Choice]) -> u32 {
    choices.iter().map(Choice::capability).max().unwrap()
}

/// The requirement the rule asks for after the strategy margin, capped at the best
/// pair there is: the margin is the strategy's alone (Fast only for a confident,
/// low-risk target; Quality always), never history's.
fn required_of(case: &Case, strategy: Strategy) -> (i32, u32) {
    let margin = match strategy {
        Strategy::Fast if case.target.fast_discount => -1,
        Strategy::Quality => 1,
        _ => 0,
    };
    let wanted = case.target.required as i32 + margin;
    (wanted, wanted.clamp(0, best(&case.choices) as i32) as u32)
}

fn hot(c: &Choice) -> bool {
    !c.covered && c.used.is_some_and(|u| u >= auto::HOT)
}

#[test]
fn selection_never_picks_an_insufficient_pair_when_a_sufficient_one_exists() {
    for mode in [
        COLD,
        Mode {
            pricing: Pricing::Partial,
            usage: true,
            history: false,
        },
        Mode {
            pricing: Pricing::Full,
            usage: true,
            history: false,
        },
        Mode {
            pricing: Pricing::Partial,
            usage: true,
            history: true,
        },
        Mode {
            pricing: Pricing::Full,
            usage: true,
            history: true,
        },
    ] {
        cases(mode, &mut |case| {
            let sel = run(case, case.strategy);
            let chosen = &case.choices[sel.index];
            let (wanted, required) = required_of(case, case.strategy);
            let ctx = format!("seed {} mode {mode:?}", case.seed);
            assert_eq!(sel.margin, wanted - case.target.required as i32, "{ctx}");
            assert_eq!(sel.required, required, "{ctx}");
            assert_eq!(
                sel.sufficient,
                wanted <= best(&case.choices) as i32,
                "{ctx}"
            );
            // The assessed requirement is a hard floor on the pair actually selected:
            // `covers` describes that pair's pool, and no history can put a pair
            // below the floor in service.
            let floor = (case.target.required as i32 + sel.margin.min(0)).max(0) as u32;
            assert_eq!(sel.covers, floor <= best(&case.choices), "{ctx}");
            if sel.covers {
                assert!(chosen.capability() >= floor, "{ctx}");
            }
            if chosen.capability() < required {
                // Only reliable local history may count a non-flagship pair one
                // level short of the strategy's extra margin (Quality's preference
                // for one more point) as sufficient; nothing else may.
                assert!(mode.history, "{ctx}");
                assert!(sel.covers && sel.margin == 1, "{ctx}");
                assert_eq!(chosen.capability() + 1, required, "{ctx}");
                assert!(chosen.history.is_some_and(|h| h.promotes()), "{ctx}");
                assert!(chosen.class != FLAGSHIP, "{ctx}");
                assert_eq!(sel.history, "promoted", "{ctx}");
            }
            if !sel.sufficient && !mode.history {
                // Unreachable: the strongest pair there is, never a weaker one.
                assert_eq!(chosen.capability(), best(&case.choices), "{ctx}");
            }
        });
    }
}

#[test]
fn a_flagship_pair_is_chosen_only_when_the_guard_allows_it() {
    for mode in [
        COLD,
        Mode {
            pricing: Pricing::Partial,
            usage: true,
            history: false,
        },
        Mode {
            pricing: Pricing::Full,
            usage: true,
            history: false,
        },
        Mode {
            pricing: Pricing::Full,
            usage: true,
            history: true,
        },
    ] {
        cases(mode, &mut |case| {
            let sel = run(case, case.strategy);
            let chosen = &case.choices[sel.index];
            if chosen.class != FLAGSHIP {
                return;
            }
            let ctx = format!("seed {} mode {mode:?}: {sel:?}", case.seed);
            match sel.guard {
                "needs_flagship" => {
                    // Nothing else is sufficient. (With history a plain pair may be
                    // demoted out of the set, so only the clean pool is exact.)
                    if !mode.history {
                        let (_, required) = required_of(case, case.strategy);
                        assert!(
                            case.choices
                                .iter()
                                .all(|c| c.class == FLAGSHIP || c.capability() < required),
                            "{ctx}"
                        );
                    }
                }
                "user_request" => assert!(case.requested, "{ctx}"),
                "economy" => {
                    assert!(case.strategy != Strategy::Fast, "{ctx}");
                    assert!(case.target.tier >= DEEP, "{ctx}");
                    assert!(chosen.cost.is_some(), "{ctx}");
                    assert_eq!(sel.cost_basis, "observed", "{ctx}");
                }
                "quality" => {
                    assert_eq!(case.strategy, Strategy::Quality, "{ctx}");
                    assert!(case.target.composite >= 2.5, "{ctx}");
                }
                other => panic!("a flagship was chosen under guard {other}: {ctx}"),
            }
            if case.strategy == Strategy::Fast {
                assert!(
                    ["needs_flagship", "user_request"].contains(&sel.guard),
                    "{ctx}"
                );
            }
            if mode.pricing == Pricing::None && !case.requested {
                // Cold start has no cost to justify one.
                assert!(["needs_flagship", "quality"].contains(&sel.guard), "{ctx}");
            }
        });
    }
}

#[test]
fn an_unpriced_comparison_runs_the_lowest_sufficient_effort_of_the_chosen_model() {
    for pricing in [Pricing::None, Pricing::Partial] {
        let mode = Mode {
            pricing,
            usage: false,
            history: false,
        };
        cases(mode, &mut |case| {
            let sel = run(case, case.strategy);
            let chosen = &case.choices[sel.index];
            let (_, required) = required_of(case, case.strategy);
            if pricing == Pricing::None {
                assert_eq!(sel.cost_basis, "prior", "seed {}", case.seed);
            }
            if sel.decided_by != "prior" || chosen.capability() < required {
                return;
            }
            // A cheaper-looking effort is not assumed without a measurement: no lower
            // sufficient effort of the same model and class is skipped. A flagship-class
            // effort of a route that is also placed lower is a different pair class (the
            // flagship guard decides on it, and the other class ranks first).
            for lower in &case.choices {
                let removed = (lower.class == FLAGSHIP) != (chosen.class == FLAGSHIP);
                assert!(
                    lower.group != chosen.group
                        || lower.effort >= chosen.effort
                        || lower.capability() < required
                        || removed,
                    "seed {} mode {mode:?}: effort {} of group {} is sufficient and lower than the chosen {}",
                    case.seed,
                    lower.effort,
                    lower.group,
                    chosen.effort
                );
            }
        });
    }
}

#[test]
fn a_fully_observed_comparison_picks_within_the_tie_band_of_the_cheapest_sufficient_pair() {
    let mode = Mode {
        pricing: Pricing::Full,
        usage: false,
        history: false,
    };
    cases(mode, &mut |case| {
        let sel = run(case, case.strategy);
        let chosen = &case.choices[sel.index];
        let (_, required) = required_of(case, case.strategy);
        assert_eq!(sel.cost_basis, "observed", "seed {}", case.seed);
        let cheapest = case
            .choices
            .iter()
            .filter(|c| c.capability() >= required)
            .filter(|c| !(sel.guard == "excluded" && c.class == FLAGSHIP))
            .filter_map(|c| c.cost)
            .fold(f64::INFINITY, f64::min);
        assert!(
            chosen.cost.unwrap() <= cheapest * (1.0 + auto::COST_TIE) + 1e-9,
            "seed {}: chose cost {:?}, cheapest sufficient {cheapest}: {sel:?}",
            case.seed,
            chosen.cost
        );
        assert!(chosen.capability() >= required, "seed {}", case.seed);
    });
}

#[test]
fn a_hot_route_is_chosen_only_when_every_eligible_route_is_hot() {
    let mode = Mode {
        pricing: Pricing::Full,
        usage: true,
        history: false,
    };
    cases(mode, &mut |case| {
        let sel = run(case, case.strategy);
        let chosen = &case.choices[sel.index];
        if !hot(chosen) {
            return;
        }
        let (_, required) = required_of(case, case.strategy);
        let cool_alternative = case.choices.iter().any(|c| {
            c.capability() >= required
                && !hot(c)
                && !(sel.guard == "excluded" && c.class == FLAGSHIP)
        });
        assert!(!cool_alternative, "seed {}: {sel:?}", case.seed);
    });
}

#[test]
fn quality_is_never_below_balanced() {
    for mode in [
        COLD,
        Mode {
            pricing: Pricing::Partial,
            usage: false,
            history: false,
        },
        Mode {
            pricing: Pricing::Full,
            usage: false,
            history: false,
        },
    ] {
        cases(mode, &mut |case| {
            let balanced = run(case, Strategy::Balanced);
            let quality = run(case, Strategy::Quality);
            let ctx = format!("seed {} mode {mode:?}", case.seed);
            // The requirement never drops, and the pair never falls short of what
            // Balanced itself asks for (unless nothing reaches it).
            assert!(quality.required >= balanced.required, "{ctx}");
            assert!(quality.capability >= balanced.required, "{ctx}");
            if mode.pricing == Pricing::None {
                // At cold start the order is purely ordinal, so the stricter
                // requirement can only move the choice up.
                assert!(
                    quality.capability >= balanced.capability,
                    "{ctx}: {quality:?} vs {balanced:?}"
                );
            }
        });
    }
}

#[test]
fn fast_never_asks_for_more_than_balanced_and_never_below_its_own_requirement() {
    let mode = Mode {
        pricing: Pricing::Partial,
        usage: false,
        history: false,
    };
    cases(mode, &mut |case| {
        let balanced = run(case, Strategy::Balanced);
        let fast = run(case, Strategy::Fast);
        let ctx = format!("seed {}", case.seed);
        assert!(fast.required <= balanced.required, "{ctx}");
        assert!(
            fast.capability >= fast.required.min(best(&case.choices)),
            "{ctx}"
        );
    });
}

#[test]
fn a_capability_floor_filters_before_history_ranks() {
    let mode = Mode {
        pricing: Pricing::Full,
        usage: true,
        history: true,
    };
    cases(mode, &mut |case| {
        let floor = (case.seed % 10) as u32;
        let sel = auto::select(
            &case.choices,
            &case.target,
            case.strategy,
            Constraints {
                min_capability: floor,
                ..Default::default()
            },
        );
        match sel {
            Some(s) => assert!(
                case.choices[s.index].capability() >= floor,
                "seed {}: history ranked a pair below the floor {floor}: {s:?}",
                case.seed
            ),
            None => assert!(
                case.choices.iter().all(|c| c.capability() < floor),
                "seed {}: an adequate pair existed for the floor {floor}",
                case.seed
            ),
        }
    });
}

/// The floor and candidate set an escalation decision filters by (the spec of
/// `escalation::decide`, restated).
fn floor_and_candidates(ask: &Ask, choices: &[Choice]) -> (u32, Vec<usize>) {
    let current = ask.current.and_then(|i| choices.get(i));
    let from = current.map_or(0, Choice::capability);
    let wanted = match ask.kind {
        Kind::Availability => ask.required.unwrap_or(from),
        Kind::Tier(tier) => auto::tier_required(tier),
        _ => ask.required.unwrap_or(from).max(from) + 1,
    };
    let floor = if ask.kind == Kind::Availability {
        wanted
    } else {
        wanted.max(from + 1)
    };
    let group = current.map(|c| c.group);
    let candidates = (0..choices.len())
        .filter(|i| match ask.kind {
            Kind::Effort => Some(choices[*i].group) == group,
            Kind::Model => Some(choices[*i].group) != group,
            _ => true,
        })
        .collect();
    (floor, candidates)
}

#[test]
fn an_escalation_strictly_raises_capability_and_refuses_only_when_nothing_qualifies() {
    for mode in [
        COLD,
        Mode {
            pricing: Pricing::Full,
            usage: true,
            history: true,
        },
        Mode {
            pricing: Pricing::Partial,
            usage: true,
            history: true,
        },
    ] {
        for seed in 0..CASES {
            let mut rng = Rng::new(seed.wrapping_add(7_000_000));
            let choices = pool(&mut rng, mode);
            if choices.is_empty() {
                continue;
            }
            let kind = match rng.below(6) {
                0 => Kind::Effort,
                1 => Kind::Model,
                2 => Kind::Tier(1 + rng.below(3)),
                3 => Kind::Step,
                _ => Kind::Availability,
            };
            let current = match kind {
                // An availability move is asked for a route that is gone.
                Kind::Availability if rng.chance(85) => None,
                _ if rng.chance(92) => Some(rng.below(choices.len())),
                _ => None,
            };
            let ask = Ask {
                kind,
                strategy: strategy(&mut rng),
                current,
                required: rng.chance(80).then(|| rng.below(10) as u32),
                base_tier: rng.below(4),
                composite: rng.below(40) as f64 / 10.0,
                evidence: rng.below(3),
                prior_changes: rng.below(3),
            };
            let ctx = format!("seed {seed} mode {mode:?} {ask:?}");
            let (floor, candidates) = floor_and_candidates(&ask, &choices);
            match decide(&choices, &[], &ask) {
                Ok(d) => {
                    let chosen = &choices[d.index];
                    assert!(chosen.capability() >= floor, "{ctx}: {d:?}");
                    assert!(candidates.contains(&d.index), "{ctx}: {d:?}");
                    if ask.kind == Kind::Availability {
                        assert_eq!(d.kind, "availability", "{ctx}");
                        assert!(ask.current.is_none(), "{ctx}");
                    } else {
                        assert!(chosen.capability() > d.from_capability, "{ctx}: {d:?}");
                        assert!(ask.prior_changes < 2, "{ctx}");
                    }
                }
                Err(code) => {
                    if [
                        "no_adequate_fallback",
                        "no_sufficient_route",
                        "quota_exhausted_for_target",
                        "already_at_ceiling",
                    ]
                    .contains(&code)
                    {
                        assert!(
                            candidates.iter().all(|i| choices[*i].capability() < floor),
                            "{ctx}: refused with {code} although a pair reaches {floor}"
                        );
                    }
                }
            }
        }
    }
}

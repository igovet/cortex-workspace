//! The provider credit and plan-usage observation model, checked exhaustively.
//!
//! Every sequence of up to three observations drawn from a closed alphabet (an
//! authenticated Codex app-server read of every shape, rollout lines of the
//! default and of another scope, and the passing of time past the freshness bound)
//! is driven through the real path: `parse_codex` -> cache `merge` -> the cache file
//! and the rollout file -> the resolver's one assessment (`usage_view`). The result
//! is compared with a small reference model written from the contract alone:
//!
//! * I1 per scope, an authenticated credit state is authoritative; a rollout line
//!   supplies credits only where none is known (never across scopes);
//! * I2 only a recognized snapshot removes a window; an unrecognized bucket is no
//!   observation and a credit-only one touches no window;
//! * I4 the ranking value counts only windows not covered by their own scope's
//!   credits, the display keeps the raw maximum, and the display flag follows the
//!   scope of that maximum (an uncovered window first on a tie);
//! * I5 authenticated credit state older than the freshness bound is unknown
//!   (never covers, never falls back to a rollout); only unlimited credits cover;
//! * I6 the credit field of a recognized scope is an observation of its own: an
//!   unreadable window set neither hides it nor loses the cached windows, and an
//!   omitted key observes nothing.
//!
//! The observed-cost journal is checked the same way, through the real refresh:
//! only a window a response newly supplied is sampled, so a credit-only read or an
//! unreadable sibling can never split a mixed interval (see the `Ledger` tests).
//!
//! A case that the contract forbids can therefore not exist without failing here,
//! whatever order the observations arrive in.
use super::{
    cost::{self, CostTable, Prompt},
    RouteEnvironment, RouteResolver,
};
use crate::config_read_model::usage_refresh::{
    merge, parse_codex, refresh, Refresh, CREDITS_MAX_AGE_SECONDS,
};
use serde_json::{json, Value};
use std::{
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
};

#[test]
fn openkodo_routing_observes_only_the_current_account_and_applicable_windows() {
    let mut rig = Rig::new();
    let env = &rig.resolver.environment;
    let config_dir = env.home.join(".config/opencode");
    std::fs::create_dir_all(&config_dir).unwrap();
    let definition = |origin: &str, key: &str| {
        json!({
            "package":"@opencode/ai/providers/openai-compatible",
            "settings":{"baseURL":origin,"apiKey":key},
            "models":{"code":{},"other":{}}
        })
    };
    let config = json!({"providers":{
        "first":definition("https://api.openkodo.ai/v1","ok_live_fixture_hot"),
        "second":definition("https://api.openkodo.ai/v1","ok_live_fixture_available"),
        "outside":definition("https://other.invalid/v1","ok_live_fixture_hot"),
    }});
    let config_path = config_dir.join("opencode.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    let at = clock();
    let report = |five: f64| {
        json!({
            "api_version":1,
            "plan_used_pct":20.0,"period_end":rfc3339(at + 86400.0),
            "window_5h_used_pct":five,"resets_5h_at":rfc3339(at + 600.0)
        })
    };
    use crate::machine::openkodo_usage::tests::seed_test_cache;
    seed_test_cache(env, "first", at, report(100.0));
    seed_test_cache(env, "second", at, report(10.0));
    let candidate = |model: &str| super::Candidate {
        connection: json!({"id":"cn_shared_opencode"}),
        entry: json!({"route":{"engine":"opencode","model":model}}),
    };
    let assert_states = |expected| {
        let routes = [
            candidate("first/code"),
            candidate("first/other"),
            candidate("second/code"),
            candidate("outside/code"),
            candidate("unknown/code"),
        ];
        let states = rig
            .resolver
            .deciding(|| {
                routes
                    .iter()
                    .map(|c| rig.resolver.usage_state(c))
                    .collect::<cortex_core::CoreResult<Vec<_>>>()
            })
            .unwrap();
        assert_eq!(states, expected);
    };
    assert_states(vec![
        (Some(100.0), true),
        (Some(100.0), true),
        (Some(20.0), false),
        (None, false),
        (None, false),
    ]);
    // An owner association can narrow a reported window to these exact model IDs.
    rig.resolver.rules["quota_windows"] =
        json!({"opencode":[{"window":"five_hour","models":["first/code"]}]});
    assert_eq!(
        rig.resolver.usage_state(&candidate("first/other")).unwrap(),
        (Some(20.0), false)
    );
    let mut changed = config;
    changed["disabled_providers"] = json!(["first"]);
    std::fs::write(config_path, changed.to_string()).unwrap();
    assert_eq!(
        rig.resolver.usage_state(&candidate("first/code")).unwrap(),
        (None, false)
    );
}

fn clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// The exact UTC rollout timestamp of an epoch second.
fn rfc3339(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// What a provider reported about credits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Unlimited,
    None,
    Unknown,
    Balance,
}

/// One observation of the closed alphabet.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// Authenticated read: a live 100% primary and this credit state.
    AuthUnlimited,
    AuthNone,
    AuthNull,
    AuthBalance,
    /// Authenticated read: a live 100% primary, `credits` key omitted.
    AuthOmitted,
    /// Authenticated read of a bucket with no recognizable snapshot.
    AuthUnrecognized,
    /// Authenticated read naming both windows as null: no window exists.
    AuthNoWindows,
    /// Authenticated credit-only read (unlimited), no window keys.
    AuthCreditOnly,
    /// Authenticated read: an unreadable primary (101%) beside a live 100% secondary.
    AuthOneUnreadable,
    /// Authenticated read: no readable window at all (an unreadable primary, the
    /// secondary omitted or null) with this explicit credit state.
    AuthUnreadableNone,
    AuthUnreadableNull,
    AuthUnreadableUnlimited,
    /// The same unreadable window set with the `credits` key omitted (no observation).
    AuthUnreadableOmitted,
    /// Rollout line of the default scope: only this credit state.
    RolloutUnlimited,
    RolloutNone,
    RolloutNull,
    /// Rollout line of the default scope: a live 100% primary, no `credits` key.
    RolloutWindow,
    /// Rollout lines of another scope: a live 100% window / unlimited credits.
    SparkWindow,
    SparkUnlimited,
    /// Time passes beyond the freshness bound of authenticated credit state.
    Age,
}

const ALPHABET: [Op; 20] = [
    Op::AuthUnlimited,
    Op::AuthNone,
    Op::AuthNull,
    Op::AuthBalance,
    Op::AuthOmitted,
    Op::AuthUnrecognized,
    Op::AuthNoWindows,
    Op::AuthCreditOnly,
    Op::AuthOneUnreadable,
    Op::AuthUnreadableNone,
    Op::AuthUnreadableNull,
    Op::AuthUnreadableUnlimited,
    Op::AuthUnreadableOmitted,
    Op::RolloutUnlimited,
    Op::RolloutNone,
    Op::RolloutNull,
    Op::RolloutWindow,
    Op::SparkWindow,
    Op::SparkUnlimited,
    Op::Age,
];

/// The reference model: what the contract says is observed, per source and scope.
/// Every window is at 100%, so only its presence and its scope's credits matter.
#[derive(Clone, Debug, Default)]
struct Model {
    cache_primary: bool,
    cache_secondary: bool,
    /// The authenticated credit state of the default scope and whether it aged out.
    cache_credit: Option<(Kind, bool)>,
    rollout_primary: bool,
    rollout_credit: Option<Kind>,
    spark_window: bool,
    spark_credit: Option<Kind>,
}

impl Model {
    fn apply(&mut self, op: Op) {
        let auth = |m: &mut Model, kind: Option<Kind>| {
            m.cache_primary = true;
            m.cache_secondary = false;
            if let Some(kind) = kind {
                m.cache_credit = Some((kind, false));
            }
        };
        match op {
            Op::AuthUnlimited => auth(self, Some(Kind::Unlimited)),
            Op::AuthNone => auth(self, Some(Kind::None)),
            Op::AuthNull => auth(self, Some(Kind::Unknown)),
            Op::AuthBalance => auth(self, Some(Kind::Balance)),
            Op::AuthOmitted => auth(self, None),
            Op::AuthUnrecognized => {}
            Op::AuthNoWindows => {
                self.cache_primary = false;
                self.cache_secondary = false;
            }
            Op::AuthCreditOnly => self.cache_credit = Some((Kind::Unlimited, false)),
            // The unreadable primary keeps its older cached value; the secondary is read.
            Op::AuthOneUnreadable => self.cache_secondary = true,
            // An unreadable window set keeps every cached window; its credit field is
            // still an observation (omitted: none).
            Op::AuthUnreadableNone => self.cache_credit = Some((Kind::None, false)),
            Op::AuthUnreadableNull => self.cache_credit = Some((Kind::Unknown, false)),
            Op::AuthUnreadableUnlimited => self.cache_credit = Some((Kind::Unlimited, false)),
            Op::AuthUnreadableOmitted => {}
            Op::RolloutUnlimited => self.rollout_credit = Some(Kind::Unlimited),
            Op::RolloutNone => self.rollout_credit = Some(Kind::None),
            Op::RolloutNull => self.rollout_credit = Some(Kind::Unknown),
            Op::RolloutWindow => self.rollout_primary = true,
            Op::SparkWindow => self.spark_window = true,
            Op::SparkUnlimited => self.spark_credit = Some(Kind::Unlimited),
            Op::Age => {
                if let Some((kind, _)) = self.cache_credit {
                    self.cache_credit = Some((kind, true));
                }
            }
        }
    }

    /// The credit state of the default scope (I1, I5).
    fn default_credit(&self) -> Option<Kind> {
        match self.cache_credit {
            Some((_, true)) => Some(Kind::Unknown),
            Some((kind, false)) => Some(kind),
            None => self.rollout_credit,
        }
    }

    /// The expected assessment: (raw, ranking, covered, exhausted, shown_covered,
    /// whether a window exists, whether an uncovered window exists, whether the
    /// default scope's credit state is displayed).
    fn expected(&self) -> Expected {
        let default_window = self.cache_primary || self.cache_secondary || self.rollout_primary;
        let covers = |k: Option<Kind>| matches!(k, Some(Kind::Unlimited | Kind::Balance));
        let default_covered = covers(self.default_credit());
        let spark_covered = covers(self.spark_credit);
        let uncovered =
            (default_window && !default_covered) || (self.spark_window && !spark_covered);
        let any = default_window || self.spark_window;
        Expected {
            raw: any.then_some(100.0),
            ranking: uncovered.then_some(100.0),
            covered: any && !uncovered,
            exhausted: uncovered,
            shown_covered: any && !uncovered,
            any_window: any,
            uncovered,
        }
    }
}

struct Expected {
    raw: Option<f64>,
    ranking: Option<f64>,
    covered: bool,
    exhausted: bool,
    shown_covered: bool,
    any_window: bool,
    uncovered: bool,
}

struct Rig {
    base: PathBuf,
    resolver: RouteResolver,
    lines: Vec<String>,
    step: f64,
}

impl Rig {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "credit-model-{}-{}",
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
            "state/cortex/quota",
            "project",
            "project/.cortex-dev",
            "credentials",
        ] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join(path))
                .unwrap();
        }
        let write = |path: &str, value: &Value| {
            let path = base.join(path);
            std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let mut record = json!({"id":"cn_fixture","engine":"codex-acp","provider":"fixture",
            "endpoint":null,"launch_command":["/bin/true"],"auth_mode":"native_account",
            "qualified":true,"state":"configured",
            "credential_ref":{"kind":"engine_native_dir","path":base.join("credentials"),"owned":false},
            "max_concurrent_sessions":4});
        record["approved_fingerprint"] = json!(super::digest(
            &serde_json::to_vec(
                &json!({"engine":record["engine"],"provider":record["provider"],
                "endpoint":record["endpoint"],"launch_command":record["launch_command"]})
            )
            .unwrap()
        ));
        write(
            "config/cortex/connections.json",
            &json!({"schema_version":1,"connections":{"cn_fixture":record}}),
        );
        write(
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
        write(
            "state/cortex/catalog/cn_fixture/cs_fixture.json",
            &json!({"snapshot_id":"cs_fixture","unavailable_reason":null,"entries":[{
                "route":{"id":id,"engine":"codex-acp","connection_id":"cn_fixture","model":"sol",
                    "supported_parameters":pairs},
                "connection_id":"cn_fixture","catalog_snapshot_id":"cs_fixture",
                "evidence":{"catalog_obtained":{"source":"discovery","adapter_version":"fixture",
                    "observed_at":"2026-11-12T00:00:00Z","evidence_ref":"no-paid-fixture"}}}]}),
        );
        let resolver = RouteResolver::load(
            &base.join("project"),
            &base.join("project/.cortex-dev"),
            RouteEnvironment {
                home: base.join("home"),
                config: base.join("config"),
                state: base.join("state"),
                routing_override: None,
            },
        )
        .unwrap();
        Self {
            base,
            resolver,
            lines: Vec::new(),
            step: 0.0,
        }
    }

    fn cache_path(&self) -> PathBuf {
        self.base.join("state/cortex/quota/cn_fixture.json")
    }
    fn rollout_path(&self) -> PathBuf {
        self.base
            .join("credentials/sessions/2026/11/12/rollout.jsonl")
    }
    fn reset(&mut self) {
        let _ = std::fs::remove_file(self.cache_path());
        let _ = std::fs::remove_dir_all(self.base.join("credentials/sessions"));
        self.lines.clear();
        self.step = 0.0;
    }
    fn cache(&self) -> Value {
        std::fs::read(self.cache_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(json!({}))
    }
    fn write_cache(&self, value: &Value) {
        let path = self.cache_path();
        std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    /// One authenticated read of the default bucket through the real parser and merge.
    fn read(&mut self, bucket: Value) {
        self.step += 1.0;
        let now = clock() - 300.0 + self.step;
        let response = json!({"id":2,"result":{"rateLimits":bucket}});
        if let Some(parsed) = parse_codex(&response, now) {
            let merged = merge(&self.cache(), &parsed, now);
            self.write_cache(&merged);
        }
    }
    fn rollout(&mut self, scope: &str, limits: Value) {
        self.step += 1.0;
        let mut limits = limits;
        limits["limit_id"] = json!(scope);
        let stamp = rfc3339(clock() - 300.0 + self.step);
        self.lines
            .push(json!({"timestamp":stamp,"payload":{"rate_limits":limits}}).to_string());
        std::fs::create_dir_all(self.rollout_path().parent().unwrap()).unwrap();
        std::fs::write(self.rollout_path(), self.lines.join("\n")).unwrap();
    }
    fn apply(&mut self, op: Op) {
        let window =
            || json!({"usedPercent":100,"windowDurationMins":10080,"resetsAt":4_102_444_800_i64});
        let bad =
            || json!({"usedPercent":101,"windowDurationMins":10080,"resetsAt":4_102_444_800_i64});
        let read = |extra: Value| {
            let mut bucket = json!({"limitId":"codex","primary":window()});
            for (key, value) in extra.as_object().unwrap() {
                bucket[key.as_str()] = value.clone();
            }
            bucket
        };
        let unlimited = json!({"hasCredits":true,"unlimited":true,"balance":null});
        match op {
            Op::AuthUnlimited => self.read(read(json!({"credits":unlimited}))),
            Op::AuthNone => {
                self.read(read(json!({"credits":{"hasCredits":false,"unlimited":false,"balance":"0"}})))
            }
            Op::AuthNull => self.read(read(json!({"credits":null}))),
            Op::AuthBalance => self.read(read(
                json!({"credits":{"hasCredits":true,"unlimited":false,"balance":"5000"}}),
            )),
            Op::AuthOmitted => self.read(read(json!({}))),
            Op::AuthUnrecognized => self.read(json!({"unexpected":1})),
            Op::AuthNoWindows => {
                self.read(json!({"limitId":"codex","primary":null,"secondary":null}))
            }
            Op::AuthCreditOnly => self.read(json!({"limitId":"codex","credits":unlimited})),
            Op::AuthOneUnreadable => self.read(json!({"limitId":"codex",
                "primary":{"usedPercent":101,"windowDurationMins":10080,"resetsAt":4_102_444_800_i64},
                "secondary":window()})),
            Op::AuthUnreadableNone => self.read(json!({"limitId":"codex",
                "primary":bad(),
                "credits":{"hasCredits":false,"unlimited":false,"balance":"0"}})),
            Op::AuthUnreadableNull => self.read(json!({"limitId":"codex",
                "primary":bad(),"secondary":bad(),"credits":null})),
            Op::AuthUnreadableUnlimited => self.read(json!({"limitId":"codex",
                "primary":bad(),"secondary":null,"credits":unlimited})),
            Op::AuthUnreadableOmitted => {
                self.read(json!({"limitId":"codex","primary":bad(),"secondary":bad()}))
            }
            Op::RolloutUnlimited => {
                self.rollout("codex", json!({"credits":{"has_credits":true,"unlimited":true}}))
            }
            Op::RolloutNone => self.rollout(
                "codex",
                json!({"credits":{"has_credits":false,"unlimited":false,"balance":"0"}}),
            ),
            Op::RolloutNull => self.rollout("codex", json!({"credits":null})),
            Op::RolloutWindow => self.rollout(
                "codex",
                json!({"primary":{"used_percent":100.0,"resets_at":4_102_444_800.0_f64}}),
            ),
            Op::SparkWindow => self.rollout(
                "spark",
                json!({"primary":{"used_percent":100.0,"resets_at":4_102_444_800.0_f64}}),
            ),
            Op::SparkUnlimited => {
                self.rollout("spark", json!({"credits":{"has_credits":true,"unlimited":true}}))
            }
            Op::Age => {
                let mut cache = self.cache();
                for entry in cache.as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
                    if let Some(at) = entry["observed_at"].as_f64() {
                        entry["observed_at"] = json!(at - CREDITS_MAX_AGE_SECONDS - 100.0);
                    }
                }
                self.write_cache(&cache);
            }
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// Every sequence of up to three observations leaves the assessment exactly as the
/// reference model says, so no ordering of sources, scopes, snapshot shapes and
/// time can restore a withdrawn credit state, erase a live window, cover another
/// scope's window or split the display flag from the scope of its percentage.
#[test]
fn every_short_observation_sequence_matches_the_credit_contract() {
    let mut rig = Rig::new();
    let mut sequences: Vec<Vec<Op>> = vec![vec![]];
    let mut frontier: Vec<Vec<Op>> = vec![vec![]];
    for _ in 0..3 {
        let mut next = Vec::new();
        for prefix in &frontier {
            for op in ALPHABET {
                let mut sequence = prefix.clone();
                sequence.push(op);
                next.push(sequence);
            }
        }
        sequences.extend(next.iter().cloned());
        frontier = next;
    }
    assert_eq!(sequences.len(), 1 + 20 + 400 + 8000);
    // The enumeration is not vacuous: every outcome class is reached.
    let (mut covered, mut exhausted, mut unobserved) = (0, 0, 0);
    for sequence in sequences {
        rig.reset();
        let mut model = Model::default();
        for op in &sequence {
            rig.apply(*op);
            model.apply(*op);
        }
        let candidate = rig
            .resolver
            .candidates
            .iter()
            .find(|c| c.model() == "sol")
            .expect("the fixture route");
        let view = rig.resolver.usage_view(candidate).unwrap();
        let want = model.expected();
        covered += usize::from(want.covered);
        exhausted += usize::from(want.exhausted);
        unobserved += usize::from(!want.any_window);
        let name = format!("{sequence:?} against {model:?}");
        assert_eq!(view.raw, want.raw, "display percentage, {name}");
        assert_eq!(view.ranking, want.ranking, "ranking value, {name}");
        assert_eq!(view.covered, want.covered, "route neutrality, {name}");
        assert_eq!(view.exhausted, want.exhausted, "eligibility, {name}");
        assert_eq!(
            view.shown_covered, want.shown_covered,
            "display flag, {name}"
        );
        if want.any_window {
            // The credit state shown is that of the scope of the displayed maximum:
            // an uncovered window's (never `sufficient`), else the covering one.
            assert_eq!(
                view.credits == "sufficient",
                !want.uncovered,
                "credit state, {name}"
            );
            if !want.uncovered {
                assert_eq!(view.credits, "sufficient", "{name}");
            }
        }
        // Credits are only ever observed: a covered state needs an unlimited report
        // or a positive purchased balance.
        if want.covered {
            let seen = [
                model.cache_credit.map(|c| c.0),
                model.rollout_credit,
                model.spark_credit,
            ];
            assert!(
                seen.contains(&Some(Kind::Unlimited)) || seen.contains(&Some(Kind::Balance)),
                "{name}"
            );
        }
    }
    assert!(
        covered > 100 && exhausted > 100 && unobserved > 100,
        "{covered} {exhausted} {unobserved}"
    );
}

/// Display and ranking are separate: a covered 100% next to another scope's uncovered
/// percentage ranks on that percentage, while the display keeps the raw maximum and
/// the credit explanation of the scope that maximum belongs to; an uncovered 100%
/// still excludes the route and wins the tie for the display.
#[test]
fn display_keeps_the_raw_maximum_and_its_own_credit_flag_while_ranking_uses_comparable_windows() {
    let mut rig = Rig::new();
    let full = |used: f64| json!({"primary":{"used_percent":used,"resets_at":4_102_444_800.0_f64}});
    for (spark, ranking, exhausted) in [
        (50.0, 50.0, false),
        (97.0, 97.0, false),
        (100.0, 100.0, true),
    ] {
        rig.reset();
        let mut covered = full(100.0);
        covered["credits"] = json!({"has_credits":true,"unlimited":true});
        rig.rollout("codex", covered);
        rig.rollout("spark", full(spark));
        let candidate = rig
            .resolver
            .candidates
            .iter()
            .find(|c| c.model() == "sol")
            .unwrap();
        let view = rig.resolver.usage_view(candidate).unwrap();
        let name = format!("spark {spark}%");
        assert_eq!(view.raw, Some(100.0), "{name}");
        assert_eq!(view.ranking, Some(ranking), "{name}");
        assert!(
            !view.covered,
            "{name}: another scope's window still ranks the route"
        );
        assert_eq!(view.exhausted, exhausted, "{name}");
        // The covered 100% is the displayed maximum unless an uncovered 100% ties it.
        assert_eq!(view.shown_covered, !exhausted, "{name}");
        assert_eq!(view.credits == "sufficient", !exhausted, "{name}");
    }
}

/// The named counterexamples of the review, as sequences of the alphabet.
#[test]
fn the_reviewed_counterexamples_are_in_the_enumerated_alphabet() {
    let mut rig = Rig::new();
    let run = |rig: &mut Rig, sequence: &[Op]| {
        rig.reset();
        for op in sequence {
            rig.apply(*op);
        }
        let candidate = rig
            .resolver
            .candidates
            .iter()
            .find(|c| c.model() == "sol")
            .unwrap();
        rig.resolver.usage_view(candidate).unwrap()
    };
    use Op::*;
    // T1 rollout unlimited, T2 authenticated none, T3 rollout replays unlimited.
    assert!(run(&mut rig, &[RolloutUnlimited, AuthNone, RolloutUnlimited]).exhausted);
    // T2 authenticated unlimited, T3 rollout copied no-credit: stays covered.
    assert!(run(&mut rig, &[AuthUnlimited, RolloutNone]).covered);
    // A live cached window survives an unrecognized bucket.
    assert!(run(&mut rig, &[AuthOmitted, AuthUnrecognized]).exhausted);
    // Stale authenticated credit never covers and never falls back to the rollout.
    assert!(run(&mut rig, &[RolloutUnlimited, AuthUnlimited, Age]).exhausted);
    // Rollout-only behaviour is unchanged.
    assert!(run(&mut rig, &[RolloutWindow, RolloutUnlimited]).covered);
    assert!(run(&mut rig, &[RolloutWindow, RolloutNone]).exhausted);
    // An unreadable window set cannot keep a revoked credit state alive: explicit none,
    // null and (through its own flags) unlimited all apply, the cached window stays,
    // and an omitted credit key observes nothing.
    assert!(run(&mut rig, &[AuthUnlimited, AuthUnreadableNone]).exhausted);
    assert!(run(&mut rig, &[AuthUnlimited, AuthUnreadableNull]).exhausted);
    assert!(run(&mut rig, &[AuthUnlimited, AuthUnreadableOmitted]).covered);
    assert!(run(&mut rig, &[AuthNone, AuthUnreadableUnlimited]).covered);
    assert!(
        run(
            &mut rig,
            &[RolloutUnlimited, AuthNone, AuthUnreadableOmitted]
        )
        .exhausted
    );
    assert!(
        run(
            &mut rig,
            &[AuthOmitted, AuthUnreadableUnlimited, AuthUnreadableNone]
        )
        .exhausted
    );
}

// ---- Observed cost: only a newly observed weekly window is a sample -------------

const CONNECTION: &str = "cn_0123456789ab";
const EPOCH: f64 = 1_800_000_000.0;
const HOUR: f64 = 3_600.0;

/// A machine state root whose quota refresh and cost journal are the real ones: every
/// poll goes through `parse_codex` -> `refresh` (merge, cache file, journal) and the
/// calibration reads the journal file back.
struct Ledger {
    base: PathBuf,
    state: PathBuf,
}

impl Ledger {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "cost-ledger-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let state = base.join("state");
        for path in [&base, &state] {
            std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        Self { base, state }
    }

    /// One authenticated poll of the default bucket; `trusted` is whether the parser
    /// accepts the response at all.
    fn poll(&self, at: f64, limits: Value, trusted: bool) {
        let mut bucket = json!({"limitId":"codex"});
        for (key, value) in limits.as_object().unwrap() {
            bucket[key.as_str()] = value.clone();
        }
        let response = json!({"id":2,"result":{"rateLimits":bucket}});
        let outcome = refresh(&self.state, CONNECTION, at, || parse_codex(&response, at)).unwrap();
        assert_eq!(outcome, Refresh::Checked { ok: trusted }, "{response}");
    }
    fn weekly(used: u64) -> Value {
        json!({"usedPercent":used,"windowDurationMins":10080,"resetsAt":4_102_444_800_i64})
    }
    fn session(used: u64) -> Value {
        json!({"usedPercent":used,"windowDurationMins":300,"resetsAt":4_102_444_800_i64})
    }
    /// A genuine observation: a session window and the weekly window at `used`.
    fn real(&self, at: f64, used: u64) {
        self.poll(
            at,
            json!({"primary":Self::session(1),"secondary":Self::weekly(used)}),
            true,
        );
    }
    /// The credits object alone: no window key, so no window observation.
    fn credit_only(&self, at: f64) {
        let unlimited = json!({"hasCredits":true,"unlimited":true,"balance":null});
        self.poll(at, json!({"credits":unlimited}), true);
    }
    /// A readable session window beside an unreadable weekly one: the cache retains
    /// the older weekly value, which is no new observation of it.
    fn unreadable_sibling(&self, at: f64) {
        self.poll(
            at,
            json!({"primary":Self::session(2),"secondary":Self::weekly(101)}),
            true,
        );
    }
    /// No readable window at all, but an explicit credit observation.
    fn unreadable_set(&self, at: f64) {
        let unlimited = json!({"hasCredits":true,"unlimited":true,"balance":null});
        let limits =
            json!({"primary":Self::weekly(101),"secondary":Self::weekly(102),"credits":unlimited});
        self.poll(at, limits, true);
    }
    fn prompt(&self, at: f64, model: &str, effort: &str, tokens: u64) {
        cost::record_prompt(
            &self.state,
            &Prompt {
                at,
                connection: CONNECTION.into(),
                engine: "codex-acp".into(),
                model: model.into(),
                effort: effort.into(),
                tokens,
            },
        );
    }
    fn samples(&self, at: f64) -> usize {
        cost::read_journal(&self.state, at).samples.len()
    }
    fn table(&self, at: f64) -> CostTable {
        cost::load(&self.state, at)
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A Sol prompt and an Astra prompt sit between every two genuine weekly
/// observations, a retained-data poll between them. The interval of the two genuine
/// observations holds two models, so nothing is attributable; the retained-data poll
/// must not make the later prompt look attributable to Astra alone.
#[test]
fn a_mixed_sol_astra_interval_is_never_split_by_a_poll_that_observed_no_weekly_window() {
    type Split = fn(&Ledger, f64);
    let splits: [(&str, Split); 3] = [
        ("credit-only poll", |l, at| l.credit_only(at)),
        ("unreadable retained weekly sibling", |l, at| {
            l.unreadable_sibling(at)
        }),
        ("unreadable window set with credits", |l, at| {
            l.unreadable_set(at)
        }),
    ];
    for (name, split) in splits {
        let ledger = Ledger::new();
        let rounds = 10;
        for round in 0..rounds {
            let t = EPOCH + round as f64 * 6.0 * HOUR;
            ledger.real(t, 10 + 2 * round);
            ledger.prompt(t + 600.0, "sol", "xhigh", 1000);
            split(&ledger, t + 1200.0);
            ledger.prompt(t + 1800.0, "astra", "medium", 1000);
        }
        let end = EPOCH + rounds as f64 * 6.0 * HOUR;
        ledger.real(end, 10 + 2 * rounds);
        assert_eq!(
            ledger.samples(end),
            rounds as usize + 1,
            "{name}: only genuine samples"
        );
        let table = ledger.table(end);
        assert_eq!(table.intervals("codex-acp", "astra"), 0, "{name}");
        assert_eq!(table.intervals("codex-acp", "sol"), 0, "{name}");
        assert!(table.is_empty(), "{name}");
    }
}

/// One model, genuine weekly observations around each of its prompts: the positive
/// control. Seven attributable intervals stay below the calibration threshold, the
/// eighth crosses it, and polls that observed no weekly window between the
/// observations change neither the interval count nor the cost.
fn single_model(noise: bool, intervals: usize) -> (Ledger, f64) {
    let ledger = Ledger::new();
    ledger.real(EPOCH, 10);
    for i in 0..intervals {
        let t = EPOCH + i as f64 * 8.0 * HOUR;
        ledger.prompt(t + 2.0 * HOUR, "sol", "high", 1000);
        if noise {
            ledger.credit_only(t + 3.0 * HOUR);
            ledger.unreadable_sibling(t + 4.0 * HOUR);
            ledger.unreadable_set(t + 5.0 * HOUR);
        }
        ledger.real(t + 8.0 * HOUR, 11 + i as u64);
    }
    let end = EPOCH + intervals as f64 * 8.0 * HOUR;
    (ledger, end)
}

#[test]
fn a_single_model_positive_control_crosses_the_calibration_threshold() {
    for noise in [false, true] {
        let (ledger, end) = single_model(noise, cost::MIN_INTERVALS - 1);
        assert!(
            ledger.table(end).is_empty(),
            "below the threshold, noise {noise}"
        );
        let (ledger, end) = single_model(noise, cost::MIN_INTERVALS);
        let table = ledger.table(end);
        assert_eq!(
            table.intervals("codex-acp", "sol"),
            cost::MIN_INTERVALS,
            "noise {noise}"
        );
        // Eight points over eight 1000-token prompts: 0.001 points per token, 1000 tokens.
        let cost = table.cost("codex-acp", "sol", "high").expect("calibrated");
        assert!((cost - 1.0).abs() < 1e-9, "noise {noise}: {cost}");
        assert_eq!(
            ledger.samples(end),
            cost::MIN_INTERVALS + 1,
            "noise {noise}"
        );
    }
}

#[test]
fn the_assistant_sets_an_opencode_route_aside_and_takes_the_next_codex_or_claude_one() {
    let rig = Rig::new();
    let route = |connection: &str, engine: &str| super::SelectedRoute {
        candidate: super::Candidate {
            connection: json!({"id":connection}),
            entry: json!({"route":{"engine":engine,"model":"m"}}),
        },
        parameters: Default::default(),
        basis: "offline_fixture",
        decision: Value::Null,
        environment: rig.resolver.environment.clone(),
    };
    // The best route is OpenCode's; once its connection is held back the next is Codex's.
    let mut asked = Vec::new();
    let chosen = super::first_without_opencode(4, |holds| {
        asked.push(holds.unavailable.len());
        Ok(Some(
            if holds
                .unavailable
                .iter()
                .any(|h| h["connection_id"] == "cn_oc")
            {
                route("cn_codex", "codex-acp")
            } else {
                route("cn_oc", "opencode")
            },
        ))
    })
    .unwrap()
    .unwrap();
    assert_eq!(chosen.engine(), "codex-acp");
    assert_eq!(asked, [0, 1]);
    // Nothing but OpenCode left: no route (never an OpenCode one), in a bounded number of asks.
    let mut count = 0;
    let none = super::first_without_opencode(2, |_| {
        count += 1;
        Ok(Some(route("cn_oc", "opencode")))
    })
    .unwrap();
    assert!(none.is_none());
    assert!(count <= 3);
    // A strategy with no route stays no route.
    assert!(super::first_without_opencode(2, |_| Ok(None))
        .unwrap()
        .is_none());
}

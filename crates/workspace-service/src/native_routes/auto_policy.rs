//! Adaptive Auto policy: a pure, deterministic mapping from an assessed task
//! difficulty to the cheapest *sufficient* model and effort.
//!
//! Nothing here performs I/O. The classifier only measures the task (closed
//! JSON schema, scores 0..=4); the policy turns scores into a target tier and
//! effort and into a required capability; selection then picks the cheapest
//! `(model, effort)` pair whose capability covers that requirement.
//!
//! Capability is derived from the owner's own tier placement, never from a
//! per-model constant:
//!
//! ```text
//! class(m, e)  = highest tier whose coordinator range for m contains e
//! cap(m, e)    = POINTS[class(m, e)] + RANK[e]
//! required     = POINTS[target tier]  + RANK[target effort]
//! ```
//!
//! Cost is the *observed* relative consumption of the provider limit per model
//! and effort (see `cost.rs`). Where no calibrated observation exists, the
//! cold-start prior is ordinal and uses no numbers: the tier the owner placed
//! the pair in, then the effort order, then plan usage, then configured order.
//! Costs are never mixed with the prior inside one comparison.
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};

/// Tier keys of the routing profile, weakest first. The profile key `flagship`
/// is shown as "Frontier" in the product.
pub const TIERS: [&str; 4] = ["light", "standard", "deep", "flagship"];
/// Concrete efforts the policy reasons about, weakest first.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Capability points of a tier placement.
const POINTS: [u32; 4] = [0, 2, 4, 6];
/// Capability rank of an effort; `max` adds cost but no capability over `xhigh`.
const RANK: [u32; 5] = [0, 1, 2, 3, 3];
const LIGHT: usize = 0;
const STANDARD: usize = 1;
const DEEP: usize = 2;
const FLAGSHIP: usize = 3;
pub const POLICY_VERSION: u32 = 1;
/// Version of the classifier prompt and schema; part of every cache key.
pub const PROMPT_VERSION: u32 = 1;
/// Bounded wait for one classification (the title job keeps its own budget). A
/// warm light-route call took 5.7 to 7.3 seconds from launch to answer, so the
/// earlier 8 seconds left no room for a cold start or for waiting out the one
/// engine start another short text of the same task may hold.
pub const CLASSIFIER_BUDGET: Duration = Duration::from_secs(20);
/// A route at or above this plan usage (percent) goes last.
pub const HOT: f64 = 95.0;
/// A flagship pair must be this much cheaper (fraction) to win by economy.
pub const ECONOMY_SAVING: f64 = 0.25;
/// A flagship pair wins by economy only below this plan usage (percent).
pub const ECONOMY_QUOTA_CEILING: f64 = 80.0;
/// Observed costs within this fraction of the cheapest count as equal.
pub const COST_TIE: f64 = 0.10;
/// Classifier confidence below this never raises the tier above Deep.
pub const LOW_CONFIDENCE: f64 = 0.6;
/// Fast reduces the requirement by one only when this confident.
const FAST_CONFIDENCE: f64 = 0.75;
/// Quality allows flagship pairs from this composite difficulty.
const QUALITY_FLAGSHIP: f64 = 2.5;
/// Local routing history needs this many effective observations of a cell
/// before it changes anything. Below that the policy is exactly the cold start.
pub const HISTORY_MIN: f64 = 8.0;
/// ... and this many before a pair one capability short may be promoted.
pub const HISTORY_PROMOTE_MIN: f64 = 20.0;
/// A cell whose shrunk first-pass rate is at or below this loses one capability.
pub const HISTORY_DEMOTE_AT: f64 = 0.6;
/// A cell whose shrunk first-pass rate is at or above this may be promoted.
pub const HISTORY_PROMOTE_AT: f64 = 0.9;
/// The first-pass rate assumed for a pair without reliable history: neutral,
/// between the demotion and promotion bounds, so priors alone never move a choice.
pub const HISTORY_PRIOR: f64 = 0.8;
/// Pseudo-observations of the prior in the shrinkage of a first-pass rate.
pub const HISTORY_PRIOR_WEIGHT: f64 = 4.0;
const MAX_CODES: usize = 6;
const MAX_TITLE: usize = 80;

pub const INTENTS: [&str; 13] = [
    "implementation",
    "debugging",
    "architecture",
    "design",
    "review",
    "investigation",
    "operations",
    "testing",
    "writing",
    "planning",
    "analysis",
    "consultation",
    "other",
];
/// The closed vocabulary of reason codes. Unknown codes from a model are dropped.
pub const REASON_CODES: [&str; 28] = [
    "trivial_edit",
    "single_file",
    "single_subsystem",
    "cross_module",
    "unclear_root_cause",
    "performance_investigation",
    "architecture_redesign",
    "large_migration",
    "security_sensitive",
    "high_regression_risk",
    "many_parallel_parts",
    "hard_to_verify",
    "needs_research",
    "fast_path_light",
    "classifier_unavailable",
    "classifier_invalid",
    "classifier_timeout",
    "low_confidence",
    // Why no classification arrived (a safe category, never an engine message):
    // no auxiliary route, the route could not be launched, or the engine failed.
    "classifier_no_route",
    "classifier_launch_failed",
    // The engine call's own safe sub-category (see `classifier_failure`).
    // `classifier_engine_error` is the single folded code older builds recorded;
    // it is still read, never written.
    "classifier_engine_error",
    "classifier_engine_failed",
    "classifier_engine_unavailable",
    "classifier_engine_busy",
    "classifier_permission_requested",
    "classifier_model_refused",
    "classifier_tool_call",
    "classifier_no_answer",
];

/// The recorded reason code for a classifier call that gave no answer, from the
/// short-text engine's own category. Only a closed set of categories survives: an
/// unknown one is the generic `classifier_engine_failed`, and no engine message
/// ever reaches a pin.
pub fn classifier_failure(reason: &str) -> &'static str {
    match reason {
        "timeout" => "classifier_timeout",
        // Another engine start held the single start slot for the whole wait, or
        // the host had no memory headroom: the engine was never started.
        "engine_start_busy" | "waiting_for_memory" | "resource_admission_unavailable" => {
            "classifier_engine_busy"
        }
        "engine_unavailable"
        | "codex_hardening_unavailable"
        | "no_read_only_mode"
        | "no_private_directory" => "classifier_engine_unavailable",
        "permission_requested" => "classifier_permission_requested",
        "model_refused" => "classifier_model_refused",
        "tool_call" => "classifier_tool_call",
        "no_answer" => "classifier_no_answer",
        _ => "classifier_engine_failed",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Strategy {
    Fast,
    #[default]
    Balanced,
    Quality,
}

impl Strategy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "fast" => Some(Self::Fast),
            "balanced" => Some(Self::Balanced),
            "quality" => Some(Self::Quality),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
        }
    }
}

/// Where a classification came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// One model call.
    Llm,
    /// The deterministic fast path (no model); only ever Light.
    FastPath,
    /// No classification could be obtained.
    Fallback,
    /// Reused for unchanged input.
    Cache,
    /// A declared complexity (a sprint task's own `low|normal|high`).
    Declared,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::FastPath => "fast_path",
            Self::Fallback => "fallback",
            Self::Cache => "cache",
            Self::Declared => "declared",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "llm" => Self::Llm,
            "fast_path" => Self::FastPath,
            "fallback" => Self::Fallback,
            "cache" => Self::Cache,
            "declared" => Self::Declared,
            _ => return None,
        })
    }
}

/// The seven difficulty dimensions, each 0..=4.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scores {
    pub reasoning: u8,
    pub scope: u8,
    pub uncertainty: u8,
    pub coordination: u8,
    pub architectural_impact: u8,
    pub regression_risk: u8,
    pub verification: u8,
}

const SCORE_KEYS: [&str; 7] = [
    "reasoning",
    "scope",
    "uncertainty",
    "coordination",
    "architectural_impact",
    "regression_risk",
    "verification",
];

impl Scores {
    fn to_json(self) -> Value {
        json!({"reasoning":self.reasoning,"scope":self.scope,"uncertainty":self.uncertainty,
            "coordination":self.coordination,"architectural_impact":self.architectural_impact,
            "regression_risk":self.regression_risk,"verification":self.verification})
    }
    fn from_json(v: &Value) -> Option<Self> {
        let field = |k: &str| v[k].as_u64().filter(|n| *n <= 4).map(|n| n as u8);
        let all = SCORE_KEYS.map(field);
        if all.iter().any(Option::is_none) {
            return None;
        }
        let n = |i: usize| all[i].unwrap();
        Some(Self {
            reasoning: n(0),
            scope: n(1),
            uncertainty: n(2),
            coordination: n(3),
            architectural_impact: n(4),
            regression_risk: n(5),
            verification: n(6),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Classification {
    pub intent: String,
    pub scores: Scores,
    /// The model's own estimate in 0..=1; a signal, not a probability.
    pub confidence: f64,
    pub reason_codes: Vec<String>,
    /// Present only when the call also generated the task title.
    pub title: Option<String>,
    pub origin: Origin,
}

fn known_code(code: &str) -> Option<&'static str> {
    REASON_CODES.iter().copied().find(|c| *c == code)
}

impl Classification {
    /// Strict parse of a classifier reply. A reply may be wrapped in a code
    /// fence or surrounded by prose; the first JSON object is used. Unknown
    /// keys are ignored, unknown reason codes dropped. An unknown intent, a
    /// missing or out-of-range score, or an out-of-range confidence is
    /// `classifier_invalid`.
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let (start, end) = (text.find('{'), text.rfind('}'));
        let (Some(start), Some(end)) = (start, end) else {
            return Err("classifier_invalid");
        };
        if end < start {
            return Err("classifier_invalid");
        }
        let value: Value =
            serde_json::from_str(&text[start..=end]).map_err(|_| "classifier_invalid")?;
        Self::from_value(&value, Origin::Llm)
    }

    fn from_value(value: &Value, origin: Origin) -> Result<Self, &'static str> {
        let intent = value["intent"]
            .as_str()
            .filter(|i| INTENTS.contains(i))
            .ok_or("classifier_invalid")?;
        let scores = Scores::from_json(&value["scores"]).ok_or("classifier_invalid")?;
        let confidence = value["confidence"]
            .as_f64()
            .filter(|c| c.is_finite() && (0.0..=1.0).contains(c))
            .ok_or("classifier_invalid")?;
        let mut codes: Vec<String> = Vec::new();
        for code in value["reason_codes"].as_array().into_iter().flatten() {
            if let Some(code) = code.as_str().and_then(known_code) {
                if !codes.iter().any(|c| c == code) && codes.len() < MAX_CODES {
                    codes.push(code.to_owned());
                }
            }
        }
        let title = value["title"]
            .as_str()
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|t| !t.is_empty())
            .map(|t| t.chars().take(MAX_TITLE).collect::<String>());
        Ok(Self {
            intent: intent.to_owned(),
            scores,
            confidence,
            reason_codes: codes,
            title,
            origin,
        })
    }

    /// The stored form (never trusted as authority: parsed again on read).
    pub fn to_json(&self) -> Value {
        let mut v = json!({"intent":self.intent,"scores":self.scores.to_json(),
            "confidence":self.confidence,"reason_codes":self.reason_codes,
            "origin":self.origin.as_str()});
        if let Some(title) = &self.title {
            v["title"] = json!(title);
        }
        v
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let origin = Origin::parse(value["origin"].as_str()?)?;
        Self::from_value(value, origin).ok()
    }

    /// No classification could be obtained; the policy then uses its safe
    /// target (never the owner's default coordinator, which may be a flagship).
    pub fn fallback(code: &'static str) -> Self {
        Self {
            intent: "other".into(),
            scores: Scores::default(),
            confidence: 0.0,
            reason_codes: vec![code.into()],
            title: None,
            origin: Origin::Fallback,
        }
    }

    /// The same classification marked as reused.
    pub fn cached(&self) -> Self {
        Self {
            origin: Origin::Cache,
            ..self.clone()
        }
    }

    /// A sprint task's declared complexity (`low|normal|high`) as a synthetic
    /// classification. High work starts at Deep with escalation armed; it no
    /// longer starts on a flagship.
    pub fn declared(complexity: &str) -> Self {
        let (scores, codes): (Scores, &[&str]) = match complexity {
            "low" => (Scores::default(), &["single_file"]),
            "high" => (
                Scores {
                    reasoning: 3,
                    scope: 3,
                    uncertainty: 3,
                    coordination: 2,
                    architectural_impact: 2,
                    regression_risk: 2,
                    verification: 2,
                },
                &["cross_module"],
            ),
            _ => (
                Scores {
                    reasoning: 2,
                    scope: 1,
                    uncertainty: 1,
                    coordination: 1,
                    architectural_impact: 1,
                    regression_risk: 1,
                    verification: 1,
                },
                &["single_subsystem"],
            ),
        };
        Self {
            intent: "implementation".into(),
            scores,
            confidence: 1.0,
            reason_codes: codes.iter().map(|c| (*c).to_owned()).collect(),
            title: None,
            origin: Origin::Declared,
        }
    }
}

struct Patterns {
    trivial: regex::Regex,
    risk: regex::Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        trivial: regex::Regex::new(
            r"(?i)(\btypo|\brename\b|\breword|\bspelling|\bcopy ?text|\bpunctuation|\bcapitali[sz]e|\blabel text|\bbutton text|опечат|переимен|орфограф|текст кнопк|надпис|перефразир)",
        )
        .unwrap(),
        risk: regex::Regex::new(
            r"(?i)(migrat|redesign|re-design|architect|security|vulnerab|refactor|performance|\brace\b|deadlock|rewrite|overhaul|concurren|миграц|архитектур|безопасн|уязвим|рефактор|производительн|гонк|взаимоблок|перепроект|переписа)",
        )
        .unwrap(),
    })
}

/// The deterministic fast path: a short, plain edit request with no risk
/// vocabulary and no attachments. It can only yield Light, never anything
/// heavier, so a wrong guess can only under-use a model (and the escalation
/// path then recovers); it never spends a flagship.
pub fn fast_path(description: &str, attachments: usize) -> Option<Classification> {
    let text = description.trim();
    if attachments != 0 || text.is_empty() || text.chars().count() > 160 {
        return None;
    }
    let p = patterns();
    if !p.trivial.is_match(text) || p.risk.is_match(text) {
        return None;
    }
    Some(Classification {
        intent: "writing".into(),
        scores: Scores::default(),
        confidence: LOW_CONFIDENCE,
        reason_codes: vec!["fast_path_light".into(), "trivial_edit".into()],
        title: None,
        origin: Origin::FastPath,
    })
}

/// The classifier prompt. The classifier never sees models, quotas or settings.
pub fn classifier_prompt(
    description: &str,
    attachments: &[(String, u64)],
    language: &str,
    with_title: bool,
) -> String {
    let files: Vec<String> = attachments
        .iter()
        .take(20)
        .map(|(name, size)| format!("{name} ({size} bytes)"))
        .collect();
    let mut text = String::new();
    text.push_str(
        "Assess the difficulty of the software task below. Reply with exactly one JSON object and nothing else.\n\
         Schema: {\"v\":1,\"intent\":<one of ",
    );
    text.push_str(&INTENTS.join("|"));
    text.push_str(
        ">,\"scores\":{\"reasoning\":0-4,\"scope\":0-4,\"uncertainty\":0-4,\"coordination\":0-4,\
         \"architectural_impact\":0-4,\"regression_risk\":0-4,\"verification\":0-4},\
         \"confidence\":0.0-1.0,\"reason_codes\":[up to 6 of ",
    );
    text.push_str(&REASON_CODES[..13].join("|"));
    text.push(']');
    if with_title {
        text.push_str(",\"title\":<task title, at most 80 characters>");
    }
    text.push_str(
        "}\nScore each dimension independently: 0 trivial, 1 small, 2 moderate, 3 hard, 4 extreme. \
         Many simple parts raise coordination, not reasoning. Do not choose a model.\n",
    );
    if with_title {
        text.push_str(&format!(
            "Write the title in the language \"{language}\".\n"
        ));
    }
    if !files.is_empty() {
        text.push_str(&format!("Attachments (names only): {}\n", files.join(", ")));
    }
    text.push_str("Task description:\n");
    text.push_str(description);
    text
}

/// Composite difficulty D' in 0..=4: weighted sum, raised to 75% of the peak
/// reasoning or architectural impact so one extreme dimension is never averaged away.
pub fn composite(s: &Scores) -> f64 {
    let d = 0.30 * f64::from(s.reasoning)
        + 0.15 * f64::from(s.uncertainty)
        + 0.15 * f64::from(s.coordination)
        + 0.15 * f64::from(s.architectural_impact)
        + 0.10 * f64::from(s.scope)
        + 0.10 * f64::from(s.regression_risk)
        + 0.05 * f64::from(s.verification);
    d.max(0.75 * f64::from(s.reasoning.max(s.architectural_impact)))
}

/// What the task needs: a target tier and effort chosen separately.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// Index into [`TIERS`].
    pub tier: usize,
    /// Index into [`EFFORTS`].
    pub effort: usize,
    pub required: u32,
    pub composite: f64,
    /// `Fast` may lower the requirement by one for a confident, low-risk task.
    pub fast_discount: bool,
    /// The tier was held below Frontier (peak rule or low confidence).
    pub capped: bool,
}

impl Target {
    pub fn tier_name(&self) -> &'static str {
        TIERS[self.tier]
    }
    pub fn effort_name(&self) -> &'static str {
        EFFORTS[self.effort]
    }
}

/// Target tier and effort from a classification. `adaptive` says whether an
/// under-estimate can be recovered by escalation; a failed classification then
/// targets Standard at medium, otherwise Deep at high, because it cannot recover.
pub fn target(c: &Classification, strategy: Strategy, adaptive: bool) -> Target {
    let make = |tier: usize, effort: usize, composite: f64, capped: bool, fast: bool| Target {
        tier,
        effort,
        required: POINTS[tier] + RANK[effort],
        composite,
        fast_discount: fast,
        capped,
    };
    if c.origin == Origin::Fallback {
        return if adaptive {
            make(STANDARD, 1, 0.0, false, false)
        } else {
            make(DEEP, 2, 0.0, false, false)
        };
    }
    let s = &c.scores;
    let d = composite(s);
    let mut tier = if d < 0.9 {
        LIGHT
    } else if d < 1.9 {
        STANDARD
    } else if d < 2.9 {
        DEEP
    } else {
        FLAGSHIP
    };
    let peak = s.reasoning.max(s.architectural_impact);
    let mut capped = false;
    if tier == FLAGSHIP && !(peak == 4 || (peak >= 3 && s.uncertainty >= 3)) {
        tier = DEEP;
        capped = true;
    }
    let low_confidence = c.confidence < LOW_CONFIDENCE;
    if low_confidence && tier == FLAGSHIP {
        tier = DEEP;
        capped = true;
    }
    // Base effort: Light low, Standard medium, Deep high, Frontier high.
    let mut effort: i32 = [0, 1, 2, 2][tier];
    if s.uncertainty >= 3 || low_confidence {
        effort += 1;
    }
    if s.reasoning <= 1 && s.uncertainty <= 1 && tier >= STANDARD {
        effort -= 1;
    }
    // xhigh is targeted only for the hardest reasoning under Quality; max never.
    let ceiling = if tier == FLAGSHIP && s.reasoning == 4 && strategy == Strategy::Quality {
        3
    } else {
        2
    };
    let effort = effort.clamp(0, ceiling) as usize;
    let fast = c.origin == Origin::Llm
        && c.confidence >= FAST_CONFIDENCE
        && s.regression_risk <= 2
        && s.architectural_impact <= 3;
    make(tier, effort, d, capped, fast)
}

/// A strategy's adjustment of the required capability.
fn margin(t: &Target, strategy: Strategy) -> i32 {
    match strategy {
        Strategy::Fast if t.fast_discount => -1,
        Strategy::Quality => 1,
        _ => 0,
    }
}

/// One selectable `(model, effort)` pair, already filtered by every hard rule
/// (owner policy, availability, quota exhaustion, effort ranges).
#[derive(Clone, Debug)]
pub struct Choice {
    /// The model route this pair belongs to. Its lowest sufficient effort always
    /// competes (the cold-start candidate); a higher sufficient effort competes
    /// when its cost is observed, because measured cost is not forced to grow with
    /// effort (see `comparable`).
    pub group: usize,
    /// Index into [`TIERS`]: the highest tier the owner placed the model in
    /// with a range containing this effort.
    pub class: usize,
    /// Index into [`EFFORTS`].
    pub effort: usize,
    /// The plan usage percent the route is ranked by: the highest real percentage
    /// of the connection's live windows that credits do not cover; `None` is unknown,
    /// not zero. Always a real observation, never a ranking surrogate.
    pub used: Option<f64>,
    /// The highest usage the provider reported over every live window, for display
    /// only (`None`: the same as `used`).
    pub shown: Option<f64>,
    /// Purchased provider credits cover this route's hot plan, so its percentage
    /// is not comparable: it is neither hot nor unknown, and no comparison of plan
    /// usage involving it is made.
    pub covered: bool,
    /// For display only: the window behind `shown` is hot and its own scope's
    /// credits cover it (see `UsageView::shown_covered`). Independent of `covered`,
    /// which decides ranking.
    pub shown_covered: bool,
    /// Position in the owner's configured order.
    pub position: usize,
    /// Calibrated observed relative cost; `None` when not (yet) observed.
    pub cost: Option<f64>,
    /// What this project's own routing history says about the pair for this
    /// kind of task; `None` is no history (cold start).
    pub history: Option<HistoryStat>,
    /// Where the owner's plan-pace balance puts this pair among the sufficient
    /// ones (lower first): `0` unless the pool mixes unlimited and plan-limited
    /// routes (`availability::pace_classes`). It only orders pairs that passed
    /// every hard rule and the sufficiency floor, never admits or removes one.
    pub pace: u8,
}

/// First-pass success of one `(model, effort)` for one kind of task, from local
/// routing history: the effective number of observations and the shrunk rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HistoryStat {
    pub n_eff: f64,
    pub p_ok: f64,
}

impl HistoryStat {
    /// Shrunk first-pass rate from decayed sums: `(ok + a*p0) / (weight + a)`.
    pub fn from_sums(weight: f64, ok: f64) -> Self {
        Self {
            n_eff: weight,
            p_ok: (ok + HISTORY_PRIOR_WEIGHT * HISTORY_PRIOR) / (weight + HISTORY_PRIOR_WEIGHT),
        }
    }
    pub fn reliable(&self) -> bool {
        self.n_eff >= HISTORY_MIN
    }
    pub fn demotes(&self) -> bool {
        self.reliable() && self.p_ok <= HISTORY_DEMOTE_AT
    }
    pub fn promotes(&self) -> bool {
        self.n_eff >= HISTORY_PROMOTE_MIN && self.p_ok >= HISTORY_PROMOTE_AT
    }
}

impl Choice {
    /// The usage percentage to show: the provider's highest live window.
    pub fn shown_percent(&self) -> Option<f64> {
        self.shown.or(self.used)
    }
    pub fn capability(&self) -> u32 {
        POINTS[self.class] + RANK[self.effort]
    }
    /// The capability history makes of this pair for `required`: one less for a
    /// pair that keeps needing rework, one more for a non-flagship pair one short
    /// that has reliably succeeded. A flagship pair is never promoted.
    fn effective(&self, required: u32) -> i64 {
        let cap = i64::from(self.capability());
        match self.history {
            Some(h) if h.demotes() => cap - 1,
            Some(h) if h.promotes() && !self.flagship() && cap + 1 == i64::from(required) => {
                cap + 1
            }
            _ => cap,
        }
    }
    /// Cost per first-pass success: observed cost over the pair's success rate.
    /// A pair without reliable history is taken at the neutral prior, so when no
    /// compared pair has history the order is exactly the observed-cost order.
    fn priced(&self) -> Option<f64> {
        self.cost.map(|c| {
            let p = self
                .history
                .filter(HistoryStat::reliable)
                .map_or(HISTORY_PRIOR, |h| h.p_ok);
            c / p.max(0.2)
        })
    }
    fn flagship(&self) -> bool {
        self.class == FLAGSHIP
    }
    fn hot(&self) -> bool {
        !self.covered && self.used.is_some_and(|u| u >= HOT)
    }
    /// The cold-start order: the owner's tier placement, the effort order, plan
    /// usage (unknown after known) and the configured order. A credit-covered
    /// route's own percentage is moot, so it takes the neutral usage of the
    /// comparison (`neutral_usage`, the middle of the comparable routes' usage;
    /// `None` when none is known, which makes it rank like an unknown one). The
    /// order stays total and the comparable routes keep their relative order
    /// whether or not a covered route is in the pool.
    fn ordinal(&self, neutral: Option<f64>) -> (usize, usize, bool, u64, usize) {
        let (unknown, bits) = if self.covered {
            match neutral {
                Some(n) => (false, n.to_bits()),
                None => (true, 0),
            }
        } else {
            (self.used.is_none(), self.used.unwrap_or(0.0).to_bits())
        };
        (self.class, self.effort, unknown, bits, self.position)
    }
}

/// The usage a credit-covered route takes in a comparison: the lower median of
/// the known plan usage of the routes that are not covered (`None` when there is
/// none). It is neither the covered route's own percentage nor an invented one:
/// it puts the route in the middle of the comparable routes, so it neither wins
/// nor loses on a number its credits made irrelevant, and the routes that can be
/// compared keep their usage order among themselves.
pub(super) fn neutral_usage(values: impl IntoIterator<Item = f64>) -> Option<f64> {
    let mut values: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    Some(values[(values.len() - 1) / 2])
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Constraints {
    /// The user named a flagship pair explicitly: the guard does not apply.
    pub flagship_requested: bool,
    /// A hard floor on the pair's nominal capability (0: none). It is a filter,
    /// applied before anything is ranked: a pair below it never competes, so
    /// local routing history (which may promote a pair one point short) only
    /// orders what passed. A checkpoint sets it to the requirement it must
    /// reach and, for an escalation, to one more than the running route.
    pub min_capability: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    /// Index into the slice given to [`select`].
    pub index: usize,
    pub capability: u32,
    /// The requirement after the strategy margin (capped at the best available).
    pub required: u32,
    pub margin: i32,
    /// `observed` when every compared pair had a calibrated cost, else `prior`.
    pub cost_basis: &'static str,
    /// `not_needed | needs_flagship | user_request | economy | quality | excluded`
    pub guard: &'static str,
    /// False when even the strongest available pair was below the requirement
    /// (after the strategy margin).
    pub sufficient: bool,
    /// The strongest available pair covers the assessed requirement itself: the
    /// requirement without a strategy's extra margin (Quality's preference for one
    /// more point is not a need), but with a discount a strategy took. A pair of a
    /// choice that does not cover it is never a route to run: it is only the
    /// strongest one that exists, kept so the classification and requirement can be
    /// retained and decided again on current holds.
    pub covers: bool,
    pub candidates: usize,
    /// `only_candidate | cost | prior`
    pub decided_by: &'static str,
    /// What local routing history did: `none | promoted | demoted | cost_per_success`.
    pub history: &'static str,
    /// Pairs history removed from the sufficient set.
    pub history_demoted: usize,
}

/// The cheapest sufficient pair, or `None` when there is nothing to choose (or
/// no pair reaches `constraints.min_capability`).
///
/// One rule: hard filters first (the nominal capability floor), then the
/// sufficient set, then the observed-cost order (the lowest sufficient pair when
/// cost cannot be compared). History only orders pairs that passed the filters.
pub fn select(
    choices: &[Choice],
    target: &Target,
    strategy: Strategy,
    constraints: Constraints,
) -> Option<Selection> {
    if constraints.min_capability == 0 {
        return select_among(choices, target, strategy, constraints);
    }
    let kept: Vec<usize> = (0..choices.len())
        .filter(|i| choices[*i].capability() >= constraints.min_capability)
        .collect();
    let pool: Vec<Choice> = kept.iter().map(|i| choices[*i].clone()).collect();
    let mut selection = select_among(&pool, target, strategy, constraints)?;
    selection.index = kept[selection.index];
    Some(selection)
}

/// Enforces the assessed requirement on the pair that is actually selected. The
/// nominal floor is the requirement without a strategy's extra margin (Quality's
/// preference for one more point is not a need) but with a discount a strategy took.
/// When the pool reaches it, a pair below it never competes: local routing history
/// (which may count a non-flagship pair one point short as sufficient for the
/// strategy's extra margin) only orders what passed, so history can never make an
/// under-capable pair the route. When nothing reaches it, the strongest pair is kept
/// as the (non-covering) answer so the classification can be retained and decided
/// again.
fn select_among(
    choices: &[Choice],
    target: &Target,
    strategy: Strategy,
    constraints: Constraints,
) -> Option<Selection> {
    let best = choices.iter().map(Choice::capability).max()?;
    let floor = (target.required as i32 + margin(target, strategy).min(0)).max(0) as u32;
    if floor > best {
        // Nothing covers the requirement: the answer is the strongest pair that
        // exists and is never a route to run, so local history takes no part in it.
        let plain: Vec<Choice> = choices
            .iter()
            .map(|c| Choice {
                history: None,
                ..c.clone()
            })
            .collect();
        return select_core(&plain, target, strategy, constraints);
    }
    if choices.iter().all(|c| c.capability() >= floor) {
        return select_core(choices, target, strategy, constraints);
    }
    let kept: Vec<usize> = (0..choices.len())
        .filter(|i| choices[*i].capability() >= floor)
        .collect();
    let pool: Vec<Choice> = kept.iter().map(|i| choices[*i].clone()).collect();
    let mut selection = select_core(&pool, target, strategy, constraints)?;
    selection.index = kept[selection.index];
    selection.candidates = choices.len();
    Some(selection)
}

fn select_core(
    choices: &[Choice],
    target: &Target,
    strategy: Strategy,
    constraints: Constraints,
) -> Option<Selection> {
    let best = choices.iter().map(Choice::capability).max()?;
    let margin = margin(target, strategy);
    let wanted = target.required as i32 + margin;
    let sufficient = wanted <= best as i32;
    let covers = target.required as i32 + margin.min(0) <= best as i32;
    let required = wanted.clamp(0, best as i32) as u32;
    // Every sufficient pair that can be compared: history may demote or promote a
    // pair; if that would leave nothing sufficient, history is ignored, so it can
    // never make the policy refuse a route. A model's lowest sufficient effort is
    // always in, and so is every higher sufficient effort with an observed cost:
    // its cost per first-pass success can be the lower one (see `comparable`).
    let sufficient_set = |with_history: bool| -> Vec<usize> {
        comparable(
            choices,
            (0..choices.len())
                .filter(|i| {
                    if with_history {
                        choices[*i].effective(required) >= i64::from(required)
                    } else {
                        choices[*i].capability() >= required
                    }
                })
                .collect(),
        )
    };
    let mut enough = sufficient_set(true);
    if enough.is_empty() {
        enough = sufficient_set(false);
    }
    let nominal = sufficient_set(false);
    let history_demoted = if enough == nominal {
        0
    } else {
        nominal.iter().filter(|i| !enough.contains(i)).count()
    };
    let (flagship, plain): (Vec<usize>, Vec<usize>) =
        enough.iter().partition(|i| choices[**i].flagship());
    // The flagship guard: a flagship-class pair competes only when it is needed,
    // asked for, demonstrably cheaper (economy), or Quality on a hard task.
    let mut guard = "not_needed";
    let mut eligible = enough.clone();
    if !flagship.is_empty() {
        if plain.is_empty() {
            guard = "needs_flagship";
        } else if constraints.flagship_requested {
            guard = "user_request";
        } else if economy(choices, &plain, &flagship, strategy, target) {
            guard = "economy";
        } else if strategy == Strategy::Quality && target.composite >= QUALITY_FLAGSHIP {
            guard = "quality";
        } else {
            guard = "excluded";
            eligible = plain;
        }
    }
    let cool: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|i| !choices[*i].hot())
        .collect();
    let pool = if cool.is_empty() { eligible } else { cool };
    // The plan-pace balance: among the sufficient pairs, the ones the owner's
    // unlimited/limited balance puts first. All zero (no change) without it.
    let best_pace = pool.iter().map(|i| choices[*i].pace).min().unwrap_or(0);
    let pool: Vec<usize> = pool
        .into_iter()
        .filter(|i| choices[*i].pace == best_pace)
        .collect();
    let observed = pool.iter().all(|i| choices[*i].cost.is_some());
    let priced = |i: &usize| choices[*i].priced().unwrap();
    // A credit-covered route's plan percentage is moot: it takes the neutral usage
    // of the routes that can be compared (a total order that neither lets it win or
    // lose on that percentage nor hides the usage order of the others).
    let neutral = neutral_usage(
        pool.iter()
            .filter(|i| !choices[**i].covered)
            .filter_map(|i| choices[*i].used),
    );
    let by_ordinal = |a: &usize, b: &usize| {
        choices[*a]
            .ordinal(neutral)
            .cmp(&choices[*b].ordinal(neutral))
    };
    let (index, decided_by) = if pool.len() == 1 {
        (pool[0], "only_candidate")
    } else if observed {
        let cheapest = pool.iter().map(priced).fold(f64::INFINITY, f64::min);
        let mut group: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|i| priced(i) <= cheapest * (1.0 + COST_TIE))
            .collect();
        if strategy == Strategy::Quality {
            // Equal cost: the more capable pair, then the ordinal order.
            group.sort_by(|a, b| {
                choices[*b]
                    .capability()
                    .cmp(&choices[*a].capability())
                    .then_with(|| by_ordinal(a, b))
            });
        } else {
            group.sort_by(by_ordinal);
        }
        (group[0], "cost")
    } else {
        // Without full observation (cold start) a model competes with its lowest
        // sufficient effort only: nothing says a higher effort is worth its cost.
        let mut ordered = lowest_per_group(choices, &pool);
        ordered.sort_by(by_ordinal);
        (ordered[0], "prior")
    };
    let promoted = choices[index].effective(required) > i64::from(choices[index].capability());
    let history = if promoted {
        "promoted"
    } else if history_demoted > 0 {
        "demoted"
    } else if decided_by == "cost"
        && pool
            .iter()
            .any(|i| choices[*i].history.is_some_and(|h| h.reliable()))
    {
        "cost_per_success"
    } else {
        "none"
    };
    Some(Selection {
        index,
        capability: choices[index].capability(),
        required,
        margin,
        cost_basis: if observed { "observed" } else { "prior" },
        guard,
        sufficient,
        covers,
        candidates: choices.len(),
        decided_by,
        history,
        history_demoted,
    })
}

/// The pairs of `ids` that are the lowest effort of their model route, counted
/// separately for flagship-class and other pairs. A route the owner placed in the
/// flagship tier at one effort and in a lower tier at another has two lowest
/// sufficient efforts, one per class: the flagship one must not hide the other,
/// or the flagship guard would see no non-flagship pair that is sufficient and
/// call the flagship pair needed.
fn lowest_per_group(choices: &[Choice], ids: &[usize]) -> Vec<usize> {
    ids.iter()
        .copied()
        .filter(|&i| {
            ids.iter().all(|&j| {
                choices[j].group != choices[i].group
                    || choices[j].flagship() != choices[i].flagship()
                    || (choices[j].effort, j) >= (choices[i].effort, i)
            })
        })
        .collect()
}

/// The sufficient pairs that take part in the comparison: each model route's
/// lowest sufficient effort (the cold-start candidate, which never needs a
/// measured cost) and every higher sufficient effort of it whose cost is
/// observed. Effort cost is measured per pair and is not forced to grow with
/// effort, and history can make a stronger effort the cheaper one per success,
/// so a pair is never dropped for being a higher effort of a model that has a
/// lower sufficient one. A higher effort without an observed cost cannot be
/// compared, so it does not take part (and cannot turn a fully observed
/// comparison into a prior one).
fn comparable(choices: &[Choice], ids: Vec<usize>) -> Vec<usize> {
    let lowest = lowest_per_group(choices, &ids);
    ids.into_iter()
        .filter(|i| lowest.contains(i) || choices[*i].cost.is_some())
        .collect()
}

/// A flagship pair may beat the cheapest non-flagship pair only on fully
/// observed costs, by a clear margin, within a calm quota window, on a hard
/// task, and never under Fast.
fn economy(
    choices: &[Choice],
    plain: &[usize],
    flagship: &[usize],
    strategy: Strategy,
    target: &Target,
) -> bool {
    if strategy == Strategy::Fast || target.tier < DEEP {
        return false;
    }
    let cost = |ids: &[usize]| -> Option<f64> {
        ids.iter()
            .map(|i| choices[*i].priced())
            .collect::<Option<Vec<_>>>()
            .map(|v| v.into_iter().fold(f64::INFINITY, f64::min))
    };
    let (Some(plain_cost), Some(flagship_cost)) = (cost(plain), cost(flagship)) else {
        return false;
    };
    let calm = flagship
        .iter()
        .filter(|i| choices[**i].priced() == Some(flagship_cost))
        .any(|i| {
            // A route whose plan is covered by credits has no busy plan window to protect.
            choices[*i].covered || choices[*i].used.is_some_and(|u| u < ECONOMY_QUOTA_CEILING)
        });
    calm && flagship_cost <= plain_cost * (1.0 - ECONOMY_SAVING)
}

/// The persisted explanation of one automatic coordinator choice. Fully
/// derived and bounded; never authority (a stored route is revalidated).
pub struct Chosen<'a> {
    pub engine: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub class: usize,
    /// The plan usage the provider reported (the real observation).
    pub used_percent: Option<f64>,
    /// Provider credits cover the hot plan percentage; it did not take part in ranking.
    pub credit_covered: bool,
}

pub fn resolution(
    source: &str,
    strategy: Strategy,
    adaptive: bool,
    c: &Classification,
    t: &Target,
    s: Option<(&Selection, &Chosen)>,
) -> Value {
    let mut v = json!({
        "v": 1,
        "policy_version": POLICY_VERSION,
        "source": source,
        "strategy": strategy.as_str(),
        "adaptive_escalation": adaptive,
        "classification": c.to_json(),
        "difficulty": {
            "composite": (t.composite * 100.0).round() / 100.0,
            "tier": t.tier_name(),
            "target_effort": t.effort_name(),
            "required_capability": t.required,
            "capped": t.capped,
        },
    });
    if let Some((sel, chosen)) = s {
        v["selection"] = json!({
            "engine": chosen.engine,
            "model": chosen.model,
            "effort": chosen.effort,
            "class": TIERS[chosen.class],
            "capability": sel.capability,
            "required": sel.required,
            "margin": sel.margin,
            "sufficient": sel.sufficient,
            "covers": sel.covers,
            "cost_basis": sel.cost_basis,
            "guard": sel.guard,
            "decided_by": sel.decided_by,
            "used_percent": chosen.used_percent,
            "candidates": sel.candidates,
        });
        // Shown only when credits made the plan percentage irrelevant, so the
        // percentage is never read as a plan that still has room.
        if chosen.credit_covered {
            v["selection"]["credit_covered"] = json!(true);
        }
        // Shown only when local routing history changed something, so a project
        // without history keeps exactly the cold-start explanation.
        if sel.history != "none" {
            v["selection"]["history"] = json!(sel.history);
            v["selection"]["history_demoted"] = json!(sel.history_demoted);
        }
    }
    v
}

/// A model's placements as `(tier index, effort indexes offered there)`; the
/// highest tier offering `effort` is the pair's class.
pub fn class_of(placements: &[(usize, Vec<usize>)], effort: usize) -> Option<usize> {
    placements
        .iter()
        .filter(|(_, efforts)| efforts.contains(&effort))
        .map(|(tier, _)| *tier)
        .max()
}

/// The effort a model without an effort selector is taken to run at: its
/// tier's natural effort (Light low, Standard medium, Deep and Frontier high).
pub fn natural_effort(tier: usize) -> usize {
    [0, 1, 2, 2][tier.min(3)]
}

/// Capability of a pair, for records (a worker's tier is its class).
pub fn capability(class: usize, effort: usize) -> u32 {
    POINTS[class.min(3)] + RANK[effort.min(4)]
}

/// Index of a concrete effort name in [`EFFORTS`].
pub fn effort_index(name: &str) -> Option<usize> {
    EFFORTS.iter().position(|e| *e == name)
}

/// Index of a profile tier key in [`TIERS`].
pub fn tier_index(name: &str) -> Option<usize> {
    TIERS.iter().position(|t| *t == name)
}

/// The capability that work at `tier` requires at its natural effort (Light 0,
/// Standard 3, Deep 6, Frontier 8): the requirement of an explicit tier request.
pub fn tier_required(tier: usize) -> u32 {
    let tier = tier.min(FLAGSHIP);
    POINTS[tier] + RANK[natural_effort(tier)]
}

/// The target after an escalation: the same assessed difficulty with a higher
/// requirement. The displayed tier is the lowest one (never below the original)
/// that reaches `required` at xhigh, and the effort is what is left over, so a
/// capability of 7 reads as Deep at xhigh rather than as a flagship.
pub fn escalated_target(base_tier: usize, composite: f64, required: u32) -> Target {
    let tier = (base_tier.min(FLAGSHIP)..=FLAGSHIP)
        .find(|t| POINTS[*t] + RANK[3] >= required)
        .unwrap_or(FLAGSHIP);
    let effort = required.saturating_sub(POINTS[tier]).min(RANK[3]) as usize;
    Target {
        tier,
        effort,
        required,
        composite,
        fast_discount: false,
        capped: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scores(r: u8, s: u8, u: u8, c: u8, a: u8, g: u8, v: u8) -> Scores {
        Scores {
            reasoning: r,
            scope: s,
            uncertainty: u,
            coordination: c,
            architectural_impact: a,
            regression_risk: g,
            verification: v,
        }
    }
    fn llm(sc: Scores, confidence: f64) -> Classification {
        Classification {
            intent: "implementation".into(),
            scores: sc,
            confidence,
            reason_codes: vec![],
            title: None,
            origin: Origin::Llm,
        }
    }

    /// The preset: Sol/Sonnet in deep high-xhigh, standard medium-high, light
    /// medium; Astra/Opus in flagship low-xhigh. Pairs as `(model, class, effort)`.
    fn preset() -> Vec<(&'static str, Choice)> {
        let mut out = Vec::new();
        let mut add = |model: &'static str, ranges: &[(usize, usize, usize)], position: usize| {
            let placements: Vec<(usize, Vec<usize>)> = ranges
                .iter()
                .map(|(t, lo, hi)| (*t, (*lo..=*hi).collect()))
                .collect();
            for effort in 0..=3 {
                if let Some(class) = class_of(&placements, effort) {
                    out.push((
                        model,
                        Choice {
                            group: position,
                            class,
                            effort,
                            used: None,
                            shown: None,
                            covered: false,
                            shown_covered: false,
                            position,
                            cost: None,
                            history: None,
                            pace: 0,
                        },
                    ));
                }
            }
        };
        let cheap = [(DEEP, 2, 3), (STANDARD, 1, 2), (LIGHT, 1, 1)];
        add("sol", &cheap, 0);
        add("sonnet", &cheap, 1);
        add("astra", &[(FLAGSHIP, 0, 3)], 2);
        add("opus", &[(FLAGSHIP, 0, 3)], 3);
        out
    }
    fn pick(
        pairs: &[(&'static str, Choice)],
        t: &Target,
        s: Strategy,
        k: Constraints,
    ) -> (&'static str, usize, Selection) {
        let choices: Vec<Choice> = pairs.iter().map(|(_, c)| c.clone()).collect();
        let sel = select(&choices, t, s, k).unwrap();
        let (model, c) = &pairs[sel.index];
        (model, c.effort, sel)
    }
    fn needs(tier: usize, effort: usize) -> Target {
        Target {
            tier,
            effort,
            required: POINTS[tier] + RANK[effort],
            composite: 1.0,
            fast_discount: false,
            capped: false,
        }
    }

    #[test]
    fn capability_follows_the_owners_placement() {
        let p = preset();
        let cap = |m: &str, e: usize| {
            p.iter()
                .find(|(n, c)| *n == m && c.effort == e)
                .unwrap()
                .1
                .capability()
        };
        // The owner's boundary: Sol xhigh equals Astra medium, beats Astra low,
        // and is below Astra high.
        assert_eq!(cap("sol", 1), 3);
        assert_eq!(cap("sol", 2), 6);
        assert_eq!(cap("sol", 3), 7);
        assert_eq!(cap("astra", 0), 6);
        assert_eq!(cap("astra", 1), 7);
        assert_eq!(cap("astra", 2), 8);
        assert_eq!(cap("sol", 3), cap("astra", 1));
        assert!(cap("sol", 3) > cap("astra", 0));
        assert!(cap("sol", 3) < cap("astra", 2));
    }

    #[test]
    fn cheapest_sufficient_pair_cold_start() {
        let p = preset();
        let k = Constraints::default();
        // Light and Standard never reach a flagship pair.
        let (m, e, sel) = pick(&p, &needs(LIGHT, 0), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 1));
        assert_eq!(sel.cost_basis, "prior");
        assert_eq!(sel.guard, "excluded");
        let (m, e, _) = pick(&p, &needs(STANDARD, 1), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 1));
        // Deep high: the cheaper model's high, not a flagship at low.
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
        // Deep needing capability 7: Sol xhigh beats Astra medium on the prior
        // (the lower tier class wins an equal capability).
        let (m, e, sel) = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 3));
        assert_eq!(sel.guard, "excluded");
        // Frontier high (8): only a flagship pair qualifies.
        let (m, e, sel) = pick(&p, &needs(FLAGSHIP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("astra", 2));
        assert_eq!(sel.guard, "needs_flagship");
    }

    /// One route the owner placed in the flagship tier at low and in Deep at high
    /// and xhigh: its flagship-class low pair must not hide its Deep pairs, or the
    /// flagship guard would call the flagship pair needed while a plain one suffices.
    #[test]
    fn a_route_placed_in_two_classes_keeps_its_lowest_effort_of_each_class() {
        let placements = vec![(FLAGSHIP, vec![0]), (DEEP, vec![2, 3])];
        let pairs: Vec<(&'static str, Choice)> = [0, 2, 3]
            .iter()
            .map(|&effort| {
                (
                    "x",
                    Choice {
                        group: 0,
                        class: class_of(&placements, effort).unwrap(),
                        effort,
                        used: None,
                        shown: None,
                        covered: false,
                        shown_covered: false,
                        position: 0,
                        cost: None,
                        history: None,
                        pace: 0,
                    },
                )
            })
            .collect();
        // Low is flagship class (capability 6), high is Deep (6), xhigh is Deep (7).
        assert_eq!(pairs[0].1.class, FLAGSHIP);
        let (_, effort, sel) = pick(
            &pairs,
            &needs(DEEP, 2),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(effort, 2, "{sel:?}");
        assert_eq!(sel.guard, "excluded");
        assert!(sel.sufficient);
        // A requirement only the Deep xhigh pair reaches (the flagship low pair is 6).
        let (_, effort, sel) = pick(
            &pairs,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(effort, 3);
        assert_eq!(sel.guard, "not_needed");
    }

    fn with_history(
        p: &mut [(&'static str, Choice)],
        model: &str,
        effort: usize,
        n_eff: f64,
        p_ok: f64,
    ) {
        let (_, c) = p
            .iter_mut()
            .find(|(m, c)| *m == model && c.effort == effort)
            .unwrap();
        c.history = Some(HistoryStat { n_eff, p_ok });
    }

    #[test]
    fn shrunk_first_pass_rate_needs_evidence_before_it_means_anything() {
        // No observations: exactly the neutral prior, which neither demotes nor promotes.
        let none = HistoryStat::from_sums(0.0, 0.0);
        assert!((none.p_ok - HISTORY_PRIOR).abs() < 1e-12);
        assert!(!none.reliable() && !none.demotes() && !none.promotes());
        // Three failures in three are too few to demote.
        let few = HistoryStat::from_sums(3.0, 0.0);
        assert!(!few.demotes());
        // Eight observations with three first-pass successes demote.
        assert!(HistoryStat::from_sums(8.0, 3.0).demotes());
        // Five of eight does not.
        assert!(!HistoryStat::from_sums(8.0, 5.0).demotes());
        // Promotion needs the larger sample and a high rate.
        assert!(!HistoryStat::from_sums(10.0, 10.0).promotes());
        assert!(HistoryStat::from_sums(20.0, 19.0).promotes());
        assert!(!HistoryStat::from_sums(20.0, 18.0).promotes());
    }

    #[test]
    fn history_below_the_minimum_changes_nothing() {
        let mut p = preset();
        let k = Constraints::default();
        let cold = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        // Seven observations of constant failure: still the cold-start choice.
        with_history(&mut p, "sol", 3, 7.0, 0.0);
        let warm = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!((cold.0, cold.1), (warm.0, warm.1));
        assert_eq!(warm.2.history, "none");
    }

    #[test]
    fn a_pair_that_keeps_needing_rework_loses_a_capability_level() {
        let mut p = preset();
        let k = Constraints::default();
        // Deep high needs capability 6: Sol high is the cold-start choice.
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
        // Sol high keeps failing first pass on this kind of task: it counts as 5, so
        // the cheaper model's next effort (xhigh, 7) serves instead, not a flagship.
        with_history(&mut p, "sol", 2, 12.0, 0.45);
        with_history(&mut p, "sonnet", 2, 12.0, 0.45);
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 3));
        assert_eq!(sel.history, "demoted");
        assert!(sel.history_demoted >= 1);
        assert_eq!(sel.guard, "excluded");
    }

    #[test]
    fn history_never_leaves_the_policy_without_a_route() {
        let mut p = preset();
        // Frontier xhigh (9) is served only by Astra and Opus xhigh. Both are
        // demoted: they are still chosen, history never refuses a route.
        for model in ["astra", "opus"] {
            with_history(&mut p, model, 3, 30.0, 0.2);
        }
        let (m, e, sel) = pick(
            &p,
            &needs(FLAGSHIP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e), ("astra", 3));
        assert!(sel.sufficient);
        assert_eq!(sel.history, "none");
    }

    #[test]
    fn history_never_makes_a_pair_below_the_assessed_requirement_the_route() {
        let mut p = preset();
        let k = Constraints::default();
        // Deep needing 7: Sol xhigh. Sol high (6) has succeeded first pass 24 of 25
        // times, yet it is below the assessed requirement: the nominal floor filters
        // it out before history orders anything, with a sufficient pair available.
        with_history(&mut p, "sol", 2, 25.0, 0.95);
        for strategy in [Strategy::Balanced, Strategy::Fast] {
            let (m, e, sel) = pick(&p, &needs(DEEP, 3), strategy, k);
            assert_eq!((m, e), ("sol", 3), "{strategy:?}");
            assert!(sel.covers && sel.capability >= 7, "{sel:?}");
            assert_ne!(sel.history, "promoted", "{sel:?}");
        }
        // A flagship pair one level short is never promoted into service, however good.
        let mut q = preset();
        with_history(&mut q, "astra", 0, 100.0, 0.99);
        let (m, _, _) = pick(&q, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!(m, "sol");
    }

    #[test]
    fn history_may_only_count_a_pair_for_the_quality_margin() {
        let mut p = preset();
        let k = Constraints::default();
        // Deep high needs 6; Quality asks for 7 as a preference. Sol high (6) covers the
        // need and has reliably succeeded, so it may count as 7 and serve ...
        with_history(&mut p, "sol", 2, 25.0, 0.95);
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Quality, k);
        assert_eq!((m, e), ("sol", 2));
        assert_eq!(sel.history, "promoted");
        assert!(
            sel.covers && sel.capability == 6 && sel.required == 7,
            "{sel:?}"
        );
        // ... but never with too few observations, and never for Balanced, where the
        // same pair simply is the requirement.
        with_history(&mut p, "sol", 2, 19.0, 0.95);
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Quality, k);
        assert_eq!((m, e), ("sol", 3));
        // A pool whose best pair is below the requirement still answers with that
        // pair, marked as not covering (it is never a route to run).
        let lone: Vec<_> = preset().into_iter().filter(|(m, _)| *m == "sol").collect();
        let mut lone = lone;
        with_history(&mut lone, "sol", 2, 25.0, 0.95);
        let (_, _, short) = pick(&lone, &needs(FLAGSHIP, 2), Strategy::Balanced, k);
        assert!(!short.covers);
    }

    #[test]
    fn cost_per_success_can_flip_a_close_call_but_only_with_evidence() {
        let costs = |p: &mut Vec<(&'static str, Choice)>| {
            for (m, c) in p.iter_mut() {
                c.used = Some(30.0);
                c.cost = Some(match (*m, c.effort) {
                    ("sol", 3) => 1.0,
                    ("astra", 1) => 0.8,
                    _ => 9.0,
                });
            }
        };
        let k = Constraints::default();
        // Without history Astra medium is only 20% cheaper: the flagship stays out.
        let mut p = preset();
        costs(&mut p);
        let (m, _, sel) = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!((m, sel.guard, sel.history), ("sol", "excluded", "none"));
        // Sol xhigh needs rework 30% of the time (not enough to demote it), Astra
        // medium almost never: per first-pass success Astra is clearly cheaper.
        with_history(&mut p, "sol", 3, 30.0, 0.7);
        with_history(&mut p, "astra", 1, 30.0, 0.95);
        let (m, e, sel) = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!((m, e, sel.guard), ("astra", 1, "economy"));
        // Fast never takes the economy branch, history or not.
        let (m, _, _) = pick(&p, &needs(DEEP, 3), Strategy::Fast, k);
        assert_eq!(m, "sol");
    }

    #[test]
    fn a_cheaper_pair_that_is_not_sufficient_never_wins() {
        let mut p = preset();
        // Sol high is observed far cheaper, but at capability 6 it cannot serve 7.
        for (m, c) in p.iter_mut() {
            c.cost = Some(match (*m, c.effort) {
                ("sol", 2) => 0.1,
                ("sol", 3) => 0.8,
                ("astra", 1) => 1.3,
                _ => 5.0,
            });
        }
        let (m, e, sel) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e), ("sol", 3));
        assert_eq!(sel.cost_basis, "observed");
    }

    /// Costs `(model, effort) -> cost`; every pair not listed costs 9.
    fn price(p: &mut [(&'static str, Choice)], listed: &[(&str, usize, f64)]) {
        for (m, c) in p.iter_mut() {
            c.used = Some(30.0);
            c.cost = Some(
                listed
                    .iter()
                    .find(|(lm, le, _)| lm == m && *le == c.effort)
                    .map_or(9.0, |(_, _, v)| *v),
            );
        }
    }

    #[test]
    fn a_higher_sufficient_effort_that_is_observed_cheaper_beats_the_lowest_one() {
        let k = Constraints::default();
        // Deep high needs 6: Sol high (6) and Sol xhigh (7) both serve. Cold start
        // takes the lowest effort.
        let mut p = preset();
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
        // Observed: Sol xhigh burns less of the limit than Sol high on this model,
        // so the stronger effort is also the cheaper sufficient pair.
        price(&mut p, &[("sol", 2, 2.0), ("sol", 3, 1.0)]);
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!(
            (m, e, sel.cost_basis, sel.decided_by),
            ("sol", 3, "observed", "cost")
        );
        assert_eq!(sel.guard, "excluded", "no flagship came in");
        // Costs within the tie band are one bucket: the lower effort stays.
        price(&mut p, &[("sol", 2, 1.05), ("sol", 3, 1.0)]);
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
        // The more expensive high effort never wins: the lowest stays when it is cheaper.
        price(&mut p, &[("sol", 2, 1.0), ("sol", 3, 2.0)]);
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
    }

    #[test]
    fn a_higher_effort_with_a_better_first_pass_rate_is_cheaper_per_success() {
        let k = Constraints::default();
        let mut p = preset();
        // Sol high is a little cheaper per prompt but needs rework a third of the
        // time (not enough to demote it); Sol xhigh almost never does.
        price(&mut p, &[("sol", 2, 1.0), ("sol", 3, 1.3)]);
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!(
            (m, e),
            ("sol", 2),
            "without history the cheaper per prompt wins"
        );
        with_history(&mut p, "sol", 2, 20.0, 0.65);
        with_history(&mut p, "sol", 3, 20.0, 0.95);
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e, sel.history), ("sol", 3, "cost_per_success"));
        // Too few observations: history changes nothing.
        with_history(&mut p, "sol", 2, 5.0, 0.65);
        with_history(&mut p, "sol", 3, 5.0, 0.95);
        let (m, e, _) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e), ("sol", 2));
    }

    #[test]
    fn a_higher_effort_without_an_observed_cost_neither_competes_nor_spoils_the_comparison() {
        let k = Constraints::default();
        let mut p = preset();
        price(&mut p, &[("sol", 2, 1.0), ("sol", 3, 0.1)]);
        // Sol xhigh has no observed cost: it cannot be compared, so Sol high stands
        // and the comparison of the others stays an observed one.
        for (m, c) in p.iter_mut() {
            if *m == "sol" && c.effort == 3 {
                c.cost = None;
            }
        }
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e, sel.cost_basis), ("sol", 2, "observed"));
        // The same holds for the lowest effort lacking a cost: nothing to compare, cold start.
        price(&mut p, &[("sol", 3, 0.1)]);
        for (m, c) in p.iter_mut() {
            if *m == "sol" && c.effort == 2 {
                c.cost = None;
            }
        }
        let (m, e, sel) = pick(&p, &needs(DEEP, 2), Strategy::Balanced, k);
        assert_eq!((m, e, sel.cost_basis), ("sol", 2, "prior"));
    }

    #[test]
    fn observed_cost_can_make_a_flagship_the_cheaper_sufficient_choice() {
        let mut p = preset();
        let set = |p: &mut Vec<(&'static str, Choice)>, sol: f64, astra: f64, used: f64| {
            for (m, c) in p.iter_mut() {
                c.used = Some(used);
                c.cost = Some(match (*m, c.effort) {
                    ("sol", 3) => sol,
                    ("astra", 1) => astra,
                    _ => 9.0,
                });
            }
        };
        // Sol xhigh is cheaper: it wins and the flagship stays out.
        set(&mut p, 0.8, 1.3, 30.0);
        let (m, e, sel) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e, sel.guard), ("sol", 3, "excluded"));
        // Sol burns thinking tokens at xhigh: Astra medium is clearly cheaper
        // (more than 25%), the window is calm, so the economy branch lets it in.
        set(&mut p, 1.4, 1.0, 30.0);
        let (m, e, sel) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(
            (m, e, sel.guard, sel.cost_basis),
            ("astra", 1, "economy", "observed")
        );
        // Not clearly cheaper (10% only): the flagship stays out.
        set(&mut p, 1.1, 1.0, 30.0);
        let (m, _, sel) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, sel.guard), ("sol", "excluded"));
        // Cheaper but its window is busy: the flagship stays out.
        set(&mut p, 1.4, 1.0, 85.0);
        let (m, _, _) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(m, "sol");
        // Fast never uses the economy branch.
        set(&mut p, 1.4, 1.0, 30.0);
        let (m, _, _) = pick(&p, &needs(DEEP, 3), Strategy::Fast, Constraints::default());
        assert_eq!(m, "sol");
        // An easy task never reaches a flagship by economy.
        set(&mut p, 1.4, 1.0, 30.0);
        let (m, _, _) = pick(
            &p,
            &needs(STANDARD, 1),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(m, "sol");
    }

    #[test]
    fn cost_and_prior_are_never_mixed() {
        let mut p = preset();
        // Only some pairs have a calibrated cost: the whole comparison is ordinal.
        for (m, c) in p.iter_mut() {
            if *m == "astra" {
                c.cost = Some(0.01);
            }
        }
        let (m, e, sel) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e, sel.cost_basis), ("sol", 3, "prior"));
    }

    #[test]
    fn strategies_change_the_requirement() {
        let p = preset();
        let k = Constraints::default();
        let mut t = needs(DEEP, 2);
        t.fast_discount = true;
        t.composite = 2.6;
        // Balanced: Sol high (6). Fast with a confident, low-risk task: capability 5
        // is enough, so a cheaper-or-equal pair is never worse. Quality: 7.
        let (_, _, balanced) = pick(&p, &t, Strategy::Balanced, k);
        let (_, _, fast) = pick(&p, &t, Strategy::Fast, k);
        let (m, e, quality) = pick(&p, &t, Strategy::Quality, k);
        assert_eq!(
            (balanced.required, fast.required, quality.required),
            (6, 5, 7)
        );
        assert_eq!(fast.margin, -1);
        // Quality on a hard task (>= 2.5) may use a flagship pair; here the
        // cheapest pair for 7 is still Sol xhigh... the flagship is allowed
        // into the pool but loses on the prior.
        assert_eq!((m, e, quality.guard), ("sol", 3, "quality"));
        // Fast's discount needs confidence; without it nothing changes.
        t.fast_discount = false;
        let (_, _, fast) = pick(&p, &t, Strategy::Fast, k);
        assert_eq!(fast.required, 6);
    }

    #[test]
    fn explicit_flagship_request_lifts_the_guard() {
        let p = preset();
        let k = Constraints {
            flagship_requested: true,
            ..Default::default()
        };
        let (_, _, sel) = pick(&p, &needs(DEEP, 3), Strategy::Balanced, k);
        assert_eq!(sel.guard, "user_request");
    }

    #[test]
    fn hot_routes_go_last_and_unknown_usage_is_not_zero() {
        let mut p = preset();
        for (m, c) in p.iter_mut() {
            if *m == "sol" {
                c.used = Some(97.0);
            }
            if *m == "sonnet" {
                c.used = None;
            }
        }
        let (m, _, _) = pick(
            &p,
            &needs(STANDARD, 1),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(m, "sonnet");
        // Known cool usage is preferred to unknown usage for equal pairs.
        for (m, c) in p.iter_mut() {
            if *m == "sol" {
                c.used = Some(40.0);
            }
        }
        let (m, _, _) = pick(
            &p,
            &needs(STANDARD, 1),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!(m, "sol");
    }

    #[test]
    fn an_unreachable_requirement_picks_the_strongest_available_pair() {
        let p: Vec<_> = preset().into_iter().filter(|(m, _)| *m == "sol").collect();
        let (m, e, sel) = pick(
            &p,
            &needs(FLAGSHIP, 2),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e), ("sol", 3));
        assert!(!sel.sufficient);
        assert!(
            !sel.covers,
            "the strongest pair below the requirement covers nothing"
        );
        assert_eq!(sel.required, 7);
    }

    /// Quality asks for one more point than the task needs. A pool that reaches the
    /// need but not the extra point still covers the task (it is a preference, not a
    /// requirement); a pool below the need does not, under any strategy.
    #[test]
    fn only_a_pool_below_the_requirement_itself_fails_to_cover_it() {
        let p: Vec<_> = preset().into_iter().filter(|(m, _)| *m == "sol").collect();
        let (_, _, quality) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Quality,
            Constraints::default(),
        );
        assert!(!quality.sufficient && quality.covers, "{quality:?}");
        let (_, _, balanced) = pick(
            &p,
            &needs(DEEP, 3),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert!(balanced.sufficient && balanced.covers);
        let (_, _, short) = pick(
            &p,
            &needs(FLAGSHIP, 2),
            Strategy::Quality,
            Constraints::default(),
        );
        assert!(!short.covers);
        let v = {
            let cl = llm(scores(2, 2, 1, 1, 1, 1, 1), 0.9);
            let t = target(&cl, Strategy::Balanced, true);
            let c = &p.iter().find(|(_, c)| c.effort == 1).unwrap().1;
            let chosen = Chosen {
                engine: "codex-acp",
                model: "sol",
                effort: Some("medium"),
                class: c.class,
                used_percent: None,
                credit_covered: false,
            };
            resolution(
                "auto",
                Strategy::Balanced,
                true,
                &cl,
                &t,
                Some((&short, &chosen)),
            )
        };
        assert_eq!(v["selection"]["covers"], false);
    }

    /// A credit-covered route takes the neutral usage of the others: the routes that
    /// can still be compared keep their usage order among themselves whether or not
    /// the covered one is in the pool, and the covered one never decides it.
    #[test]
    fn credit_coverage_of_one_route_keeps_the_usage_order_of_the_others() {
        let k = Constraints::default();
        let t = needs(STANDARD, 1);
        for (sol, sonnet, cooler) in [(60.0, 10.0, "sonnet"), (10.0, 60.0, "sol")] {
            let mut p = preset();
            usage(&mut p, "sol", Some(sol), false);
            usage(&mut p, "sonnet", Some(sonnet), false);
            let (without, _, _) = pick(&p, &t, Strategy::Balanced, k);
            assert_eq!(without, cooler);
            // A third equivalent route (configured last) is covered at 100%.
            let extra: Vec<_> = p
                .iter()
                .filter(|(m, _)| *m == "sol")
                .map(|(_, c)| {
                    (
                        "third",
                        Choice {
                            group: 9,
                            position: 2,
                            ..c.clone()
                        },
                    )
                })
                .collect();
            p.extend(extra);
            usage(&mut p, "third", Some(100.0), true);
            let (with, _, _) = pick(&p, &t, Strategy::Balanced, k);
            assert_eq!(with, cooler, "sol {sol} sonnet {sonnet}");
        }
        // With no known usage among the others the covered route is just unknown:
        // the configured order decides, as before.
        let mut p = preset();
        usage(&mut p, "sol", None, false);
        usage(&mut p, "sonnet", Some(100.0), true);
        assert_eq!(pick(&p, &t, Strategy::Balanced, k).0, "sol");
        assert_eq!(neutral_usage([60.0, 10.0]), Some(10.0));
        assert_eq!(neutral_usage([]), None);
    }

    #[test]
    fn a_pool_of_only_flagships_still_routes() {
        let p: Vec<_> = preset()
            .into_iter()
            .filter(|(m, _)| matches!(*m, "astra" | "opus"))
            .collect();
        let (m, e, sel) = pick(
            &p,
            &needs(LIGHT, 0),
            Strategy::Balanced,
            Constraints::default(),
        );
        assert_eq!((m, e), ("astra", 0));
        assert_eq!(sel.guard, "needs_flagship");
    }

    #[test]
    fn tier_and_effort_are_chosen_separately() {
        // Trivial.
        let t = target(
            &llm(scores(0, 0, 0, 0, 0, 0, 0), 0.9),
            Strategy::Balanced,
            true,
        );
        assert_eq!((t.tier, t.effort, t.required), (LIGHT, 0, 0));
        // Understood, moderate.
        let t = target(
            &llm(scores(2, 2, 1, 1, 1, 1, 1), 0.9),
            Strategy::Balanced,
            true,
        );
        assert_eq!((t.tier, t.effort), (STANDARD, 1));
        // Uncertain: same tier, one effort step higher.
        let base = target(
            &llm(scores(2, 2, 1, 1, 1, 1, 1), 0.9),
            Strategy::Balanced,
            true,
        );
        let unsure = target(
            &llm(scores(2, 2, 3, 1, 1, 1, 1), 0.9),
            Strategy::Balanced,
            true,
        );
        assert!(unsure.effort > base.effort || unsure.tier > base.tier);
        // Large but mechanical: effort one step lower.
        let wide = target(
            &llm(scores(1, 4, 1, 4, 1, 2, 2), 0.9),
            Strategy::Balanced,
            true,
        );
        assert_eq!(wide.tier, STANDARD);
        assert_eq!(wide.effort, 0);
        // Deep reasoning on a contained problem: Deep tier at high.
        let t = target(
            &llm(scores(3, 2, 2, 2, 2, 2, 2), 0.9),
            Strategy::Balanced,
            true,
        );
        assert_eq!((t.tier, t.effort), (DEEP, 2));
    }

    #[test]
    fn frontier_needs_a_peak_and_low_confidence_never_reaches_it() {
        // A peak of 3 together with uncertainty 3 is enough for Frontier.
        let t = target(
            &llm(scores(3, 4, 3, 4, 3, 3, 3), 0.9),
            Strategy::Balanced,
            true,
        );
        assert!(composite(&scores(3, 4, 3, 4, 3, 3, 3)) >= 2.9);
        assert_eq!(t.tier, FLAGSHIP);
        // A genuine peak: Frontier.
        let hard = scores(4, 4, 3, 4, 4, 3, 3);
        let t = target(&llm(hard, 0.95), Strategy::Balanced, true);
        assert_eq!(t.tier, FLAGSHIP);
        assert_eq!(t.effort, 2);
        // Quality adds xhigh only for the hardest reasoning.
        let t = target(&llm(hard, 0.95), Strategy::Quality, true);
        assert_eq!(t.effort, 3);
        // Low confidence caps at Deep and raises the effort instead.
        let t = target(&llm(hard, 0.4), Strategy::Balanced, true);
        assert_eq!(t.tier, DEEP);
        assert!(t.capped);
        assert_eq!(t.effort, 2);
        // Many high scores but no extreme peak and low uncertainty: capped at Deep.
        let flat = scores(3, 4, 2, 4, 3, 4, 4);
        assert!(composite(&flat) >= 2.9);
        let t = target(&llm(flat, 0.9), Strategy::Balanced, true);
        assert_eq!(t.tier, DEEP);
        assert!(t.capped);
    }

    #[test]
    fn a_failed_classification_targets_standard_or_deep_never_frontier() {
        let f = Classification::fallback("classifier_timeout");
        let adaptive = target(&f, Strategy::Balanced, true);
        assert_eq!(
            (adaptive.tier, adaptive.effort, adaptive.required),
            (STANDARD, 1, 3)
        );
        let fixed = target(&f, Strategy::Quality, false);
        assert_eq!((fixed.tier, fixed.effort, fixed.required), (DEEP, 2, 6));
        assert_eq!(f.reason_codes, ["classifier_timeout"]);
    }

    /// Every category the short-text engine can return keeps its own recorded
    /// reason (the folded `classifier_engine_error` is no longer written), no
    /// engine message is ever part of one, and each survives the pin's round trip.
    #[test]
    fn each_engine_failure_category_has_its_own_recorded_reason() {
        let expected = [
            ("timeout", "classifier_timeout"),
            ("engine_start_busy", "classifier_engine_busy"),
            ("waiting_for_memory", "classifier_engine_busy"),
            ("resource_admission_unavailable", "classifier_engine_busy"),
            ("engine_unavailable", "classifier_engine_unavailable"),
            (
                "codex_hardening_unavailable",
                "classifier_engine_unavailable",
            ),
            ("no_read_only_mode", "classifier_engine_unavailable"),
            ("no_private_directory", "classifier_engine_unavailable"),
            ("engine_failed", "classifier_engine_failed"),
            ("permission_requested", "classifier_permission_requested"),
            ("model_refused", "classifier_model_refused"),
            ("tool_call", "classifier_tool_call"),
            ("no_answer", "classifier_no_answer"),
            // An unknown category (never an engine message) is the generic failure.
            ("Rpc(1001): secret text", "classifier_engine_failed"),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (engine, recorded) in expected {
            assert_eq!(classifier_failure(engine), recorded, "{engine}");
            assert!(REASON_CODES.contains(&recorded), "{recorded}");
            let fallback = Classification::fallback(recorded);
            let back = Classification::from_json(&fallback.to_json()).unwrap();
            assert_eq!(back.reason_codes, [recorded]);
            assert_eq!(back.origin, Origin::Fallback);
            seen.insert(recorded);
        }
        assert!(!seen.contains("classifier_engine_error"));
        // The no-route and launch-failure categories stay distinct from every engine one.
        assert!(
            !seen.contains("classifier_no_route") && !seen.contains("classifier_launch_failed")
        );
        // A pin recorded by an older build still reads.
        let old = Classification::fallback("classifier_engine_error");
        assert_eq!(
            Classification::from_json(&old.to_json())
                .unwrap()
                .reason_codes,
            ["classifier_engine_error"]
        );
    }

    #[test]
    fn declared_sprint_complexity_maps_to_light_standard_and_deep() {
        let t = |c| target(&Classification::declared(c), Strategy::Balanced, true);
        assert_eq!(t("low").tier, LIGHT);
        assert_eq!(t("normal").tier, STANDARD);
        // High no longer starts on a flagship.
        assert_eq!(t("high").tier, DEEP);
    }

    #[test]
    fn the_parser_is_strict_and_tolerant_of_wrapping() {
        let ok = r#"```json
{"v":1,"intent":"debugging","scores":{"reasoning":2,"scope":2,"uncertainty":3,"coordination":1,
"architectural_impact":1,"regression_risk":2,"verification":2},"confidence":0.82,
"reason_codes":["unclear_root_cause","made_up","unclear_root_cause","single_subsystem"],
"title":"  Fix  the flaky   test  ","extra":true}
```"#;
        let c = Classification::parse(ok).unwrap();
        assert_eq!(c.intent, "debugging");
        assert_eq!(c.scores.uncertainty, 3);
        assert_eq!(c.reason_codes, ["unclear_root_cause", "single_subsystem"]);
        assert_eq!(c.title.as_deref(), Some("Fix the flaky test"));
        assert_eq!(c.origin, Origin::Llm);
        // Round trip through the stored form.
        let stored = c.cached().to_json();
        assert_eq!(
            Classification::from_json(&stored).unwrap().origin,
            Origin::Cache
        );
        for bad in [
            "",
            "no json here",
            r#"{"intent":"debugging"}"#,
            r#"{"intent":"nonsense","scores":{"reasoning":1,"scope":1,"uncertainty":1,"coordination":1,"architectural_impact":1,"regression_risk":1,"verification":1},"confidence":0.5}"#,
            r#"{"intent":"debugging","scores":{"reasoning":5,"scope":1,"uncertainty":1,"coordination":1,"architectural_impact":1,"regression_risk":1,"verification":1},"confidence":0.5}"#,
            r#"{"intent":"debugging","scores":{"reasoning":1,"scope":1,"uncertainty":1,"coordination":1,"architectural_impact":1,"regression_risk":1},"confidence":0.5}"#,
            r#"{"intent":"debugging","scores":{"reasoning":1,"scope":1,"uncertainty":1,"coordination":1,"architectural_impact":1,"regression_risk":1,"verification":1},"confidence":1.5}"#,
            r#"{"intent":"debugging","scores":{"reasoning":1.5,"scope":1,"uncertainty":1,"coordination":1,"architectural_impact":1,"regression_risk":1,"verification":1},"confidence":0.5}"#,
        ] {
            assert_eq!(
                Classification::parse(bad),
                Err("classifier_invalid"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_fast_path_only_yields_light_for_plain_short_edits() {
        let c = fast_path("Fix the typo in the settings title", 0).unwrap();
        assert_eq!(c.origin, Origin::FastPath);
        assert_eq!(target(&c, Strategy::Quality, true).tier, LIGHT);
        assert!(fast_path("Исправить опечатку в заголовке", 0).is_some());
        // Risk vocabulary, attachments, length or a missing edit pattern: no fast path.
        assert!(fast_path("Fix the typo and migrate the database", 0).is_none());
        assert!(fast_path("Fix the typo in README", 1).is_none());
        assert!(fast_path("Исправить опечатку и переписать архитектуру", 0).is_none());
        assert!(fast_path(&format!("typo {}", "x".repeat(200)), 0).is_none());
        assert!(fast_path("Add a new REST API", 0).is_none());
        assert!(fast_path("   ", 0).is_none());
    }

    #[test]
    fn the_prompt_never_names_models_and_carries_the_title_request() {
        let p = classifier_prompt("Do X", &[("a.png".into(), 10)], "ru", true);
        assert!(p.contains("\"title\""));
        assert!(p.contains("a.png (10 bytes)"));
        assert!(p.ends_with("Do X"));
        let q = classifier_prompt("Do X", &[], "en", false);
        assert!(!q.contains("\"title\""));
        assert!(!q.to_lowercase().contains("astra"));
    }

    #[test]
    fn resolution_is_bounded_and_complete() {
        let c = llm(scores(3, 2, 2, 2, 2, 2, 2), 0.9);
        let t = target(&c, Strategy::Balanced, true);
        let sel = Selection {
            index: 0,
            capability: 6,
            required: 6,
            margin: 0,
            cost_basis: "prior",
            guard: "excluded",
            sufficient: true,
            covers: true,
            candidates: 4,
            decided_by: "prior",
            history: "none",
            history_demoted: 0,
        };
        let chosen = Chosen {
            engine: "codex-acp",
            model: "sol",
            effort: Some("high"),
            class: DEEP,
            used_percent: Some(31.0),
            credit_covered: false,
        };
        let v = resolution(
            "auto",
            Strategy::Balanced,
            true,
            &c,
            &t,
            Some((&sel, &chosen)),
        );
        assert_eq!(v["difficulty"]["tier"], "deep");
        assert_eq!(v["selection"]["class"], "deep");
        assert_eq!(v["strategy"], "balanced");
        assert!(v.to_string().len() < 4096);
    }

    fn usage(p: &mut [(&'static str, Choice)], model: &str, used: Option<f64>, covered: bool) {
        for (m, c) in p.iter_mut().filter(|(m, _)| *m == model) {
            let _ = m;
            c.used = used;
            c.covered = covered;
            c.shown_covered = covered;
        }
    }

    /// Credit coverage is neither hot, unknown nor a number: a covered route does
    /// not win on plan usage against a cooler competitor and does not lose to a
    /// hotter or unknown one. Equal pairs fall to the configured order.
    #[test]
    fn a_credit_covered_route_is_on_par_with_any_competitor_usage() {
        let k = Constraints::default();
        let t = needs(STANDARD, 1);
        // Sol (configured first) is covered at 100%: a cooler Sonnet no longer wins
        // on usage, a hotter or unknown one does not matter either.
        for rival in [Some(20.0), Some(80.0), Some(97.0), None] {
            let mut p = preset();
            usage(&mut p, "sol", Some(100.0), true);
            usage(&mut p, "sonnet", rival, false);
            let (m, e, _) = pick(&p, &t, Strategy::Balanced, k);
            assert_eq!((m, e), ("sol", 1), "rival {rival:?}");
        }
        // Sonnet (configured second) is covered: it does not beat Sol at 80 either,
        // as it did when ranked at an invented 50.
        for rival in [Some(20.0), Some(80.0), None] {
            let mut p = preset();
            usage(&mut p, "sol", rival, false);
            usage(&mut p, "sonnet", Some(100.0), true);
            let (m, _, _) = pick(&p, &t, Strategy::Balanced, k);
            assert_eq!(m, "sol", "rival {rival:?}");
        }
        // The same pair without coverage keeps real exhaustion-adjacent behavior:
        // a hot plan goes last.
        let mut p = preset();
        usage(&mut p, "sol", Some(100.0), false);
        usage(&mut p, "sonnet", Some(20.0), false);
        let (m, _, _) = pick(&p, &t, Strategy::Balanced, k);
        assert_eq!(m, "sonnet");
        // Coverage never hides the real percentage in the record.
        let mut p = preset();
        usage(&mut p, "sol", Some(100.0), true);
        let (_, c) = p
            .iter()
            .find(|(m, c)| *m == "sol" && c.effort == 1)
            .unwrap();
        let c = c.clone();
        let chosen = Chosen {
            engine: "codex-acp",
            model: "sol",
            effort: Some("medium"),
            class: c.class,
            used_percent: c.used,
            credit_covered: c.shown_covered,
        };
        let cl = llm(scores(2, 2, 1, 1, 1, 1, 1), 0.9);
        let target = target(&cl, Strategy::Balanced, true);
        let sel = pick(&p, &t, Strategy::Balanced, k).2;
        let v = resolution(
            "auto",
            Strategy::Balanced,
            true,
            &cl,
            &target,
            Some((&sel, &chosen)),
        );
        assert_eq!(v["selection"]["used_percent"], 100.0);
        assert_eq!(v["selection"]["credit_covered"], true);
    }
}

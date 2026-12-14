//! Compile a complete routing proposal from observed model capabilities and owner choices.
use super::*;

const CLAUDE: &str = "claude-agent-acp";
const CODEX: &str = "codex-acp";
const OPEN: &str = "opencode";
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub(super) const WORK: [&str; 14] = [
    "implementation",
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Light,
    Standard,
    Deep,
    Flagship,
}

fn class(e: &str, m: &str) -> Option<(Class, &'static str)> {
    use Class::*;
    match (e, m) {
        (CLAUDE, "opus") => Some((Flagship, "opus")),
        (CLAUDE, "sonnet") => Some((Deep, "sonnet")),
        (CLAUDE, "haiku") => Some((Light, "haiku")),
        (CODEX, "gpt-6.2-astra") => Some((Flagship, "astra")),
        (CODEX, "gpt-6.2-sol") => Some((Deep, "sol")),
        (CODEX, "gpt-6.1-terra") => Some((Standard, "terra")),
        (CODEX, "gpt-6-luna") => Some((Light, "luna")),
        (OPEN, _) => Some((Standard, "opt-in")),
        _ => None,
    }
}

struct Model<'a> {
    engine: &'a str,
    id: &'a str,
    class: Class,
    family: &'static str,
    efforts: Vec<&'static str>,
    unique: bool,
}
impl Model<'_> {
    fn choice(&self) -> Value {
        json!({"engine":self.engine,"model":self.id})
    }
    fn label(&self) -> String {
        format!("{}/{}", self.engine, self.id)
    }
}

fn eligible(view: &Value, selected: &[Pair], opt_in: &[Pair]) -> Result<Vec<Pair>> {
    let deny = &view["config"]["surfaces"]["routing"]["deny"];
    let mut out = Vec::new();
    for pair @ (e, m) in selected {
        let observed = each(&view["config"]["catalogue"][e]["models"])
            .any(|v| v["id"] == m.as_str() && v["observed"] == true);
        if !observed {
            return Err(refuse(
                "model_not_in_catalog",
                format!("{e}/{m} is not in the observed catalog. Refresh Models or deselect it."),
            ));
        }
        let denied = each(deny)
            .any(|v| v == m || v == &json!(format!("{e}/{m}")) || v == &json!(format!("{e}/*")));
        if denied && opt_in.contains(pair) {
            return Err(refuse(
                "invalid_automation_opt_in",
                "An opted-in model is denied by Settings routing.",
            ));
        }
        if !denied && (e != OPEN || opt_in.contains(pair)) && class(e, m).is_some() {
            if m.contains([';', '=']) {
                return Err(refuse("unsupported_backup_identity",format!("{e}/{m} cannot be encoded as an exact backup condition; leave it manual-only.")));
            }
            out.push(pair.clone());
        }
    }
    Ok(out)
}

fn rule_order(goal: &str, work: &str) -> &'static [&'static str] {
    match (goal, work) {
        ("saving", "review") => &["sonnet", "sol", "terra"],
        ("saving", "investigation") => &["luna", "haiku", "terra", "sol"],
        ("saving", "planning" | "design" | "consultation") => &["sol", "terra", "luna"],
        ("saving", _) => &["terra", "sol", "luna", "haiku"],
        ("balanced", "review" | "planning" | "analysis") => &["sonnet", "sol", "terra", "opus"],
        ("balanced", "investigation") => &["haiku", "luna", "terra", "sol"],
        ("balanced", "design" | "implementation_frontend_design" | "consultation" | "writing") => {
            &["opus", "astra", "sol", "sonnet"]
        }
        ("balanced", "implementation" | "implementation_backend" | "implementation_frontend") => {
            &["sol", "sonnet", "terra"]
        }
        ("balanced", _) => &["sol", "terra", "sonnet"],
        ("quality", "planning" | "consultation") => &["opus", "astra", "sonnet", "sol"],
        ("quality", "review") => &["opus", "sonnet", "astra", "sol"],
        ("quality", "testing") => &["sol", "terra", "astra", "sonnet"],
        ("quality", "design" | "implementation_frontend_design") => {
            &["astra", "opus", "sol", "sonnet"]
        }
        // Light models lead only when they are automatic; Quality first normally
        // leaves them manual-only, so the strongest executors then research.
        ("quality", "investigation") => &["luna", "haiku", "sol", "sonnet", "terra"],
        _ => &["sol", "astra", "opus", "sonnet", "terra"],
    }
}

fn sorted<'a, 'b>(models: &'a [Model<'b>], order: &[&str]) -> Vec<&'a Model<'b>> {
    let mut out: Vec<_> = models.iter().collect();
    out.sort_by_key(|m| {
        (
            order
                .iter()
                .position(|f| *f == m.family)
                .unwrap_or(order.len()),
            m.engine,
            m.id,
        )
    });
    out
}

/// Whether a model of this class takes part in the goal's automatic lists.
/// Spend first leaves flagships to manual choice. Quality first leaves the light and
/// standard models to manual choice as well, but only while at least two deep or
/// flagship models remain so every work kind keeps a primary and a backup. A model
/// a custom proposal names as a primary always stays eligible.
fn automatic(goal: &str, class: Class, strong_pool: bool, named: bool) -> bool {
    match goal {
        "saving" => class != Class::Flagship,
        "quality" => named || !strong_pool || class >= Class::Deep,
        _ => true,
    }
}

/// The model family a provider's separate Claude quota window belongs to.
/// Aggregate Claude/Codex windows and any unknown window carry no family.
fn family_window(engine: &str, window: &str) -> Option<&'static str> {
    match (engine, window) {
        (CLAUDE, "seven_day_opus") => Some("opus"),
        (CLAUDE, "seven_day_sonnet") => Some("sonnet"),
        (CLAUDE, "seven_day_haiku") => Some("haiku"),
        _ => None,
    }
}

/// Whether an observed provider window covers this automatic model.
fn window_covers(engine: &str, window: &str, model: &Model<'_>) -> bool {
    match (engine, window) {
        (CLAUDE, "five_hour" | "seven_day") | (CODEX, "primary" | "secondary") => true,
        _ => family_window(engine, window) == Some(model.family),
    }
}

fn build(
    view: &Value,
    current: &Value,
    pool: &[Pair],
    goal: &str,
    custom: &Value,
    reference_quota: &Value,
) -> Result<(Value, Value)> {
    use Class::*;
    // The goal's automatic pool: the only models that receive tiers, work, quota windows
    // or auxiliary jobs. A selected model the goal leaves manual-only is never in it.
    let mut models = Vec::new();
    let strong_pool = pool
        .iter()
        .filter(|(e, id)| class(e, id).is_some_and(|(c, _)| c >= Deep))
        .count()
        >= 2;
    for (e, id) in pool {
        let (class, family) = class(e, id).expect("classified eligible model");
        if goal == "saving" && class == Flagship {
            continue;
        }
        let named = custom.as_object().is_some_and(|c| {
            c.values()
                .any(|v| v["engine"] == e.as_str() && v["model"] == id.as_str())
        });
        let auto = automatic(goal, class, strong_pool, named);
        let rows: Vec<_> = each(&view["config"]["catalogue"][e]["models"])
            .filter(|m| m["id"] == id.as_str() && m["observed"] == true)
            .collect();
        let efforts: Vec<_> = EFFORTS
            .into_iter()
            .filter(|effort| {
                let index = EFFORTS.iter().position(|v| v == effort).unwrap();
                let min = if class == Flagship && goal == "quality" {
                    2
                } else if class == Flagship {
                    1
                } else {
                    0
                };
                let max = match (goal, class) {
                    ("saving", _) | (_, Light) => 1,
                    ("balanced", _) | ("quality", Standard) => 2,
                    ("quality", Flagship) => 4,
                    _ => 3,
                };
                (min..=max).contains(&index)
                    && rows.iter().all(|row| {
                        each(&row["efforts"]).any(|e| {
                            e.as_str()
                                .or_else(|| e["id"].as_str())
                                .or_else(|| e["value"].as_str())
                                == Some(*effort)
                        })
                    })
            })
            .collect();
        if !efforts.iter().any(|e| *e != "max") {
            if auto {
                return Err(refuse("insufficient_model_efforts", format!("{e}/{id} has no observed effort in the preset's range. Refresh Models or deselect it.")));
            }
            continue;
        }
        let make = || Model {
            engine: e,
            id,
            class,
            family,
            efforts: efforts.clone(),
            unique: rows.len() == 1,
        };
        if auto {
            models.push(make());
        }
    }
    let wanted = if goal == "quality" { "high" } else { "medium" };
    let order: &[&str] = match goal {
        "saving" => &["terra", "sol"],
        "balanced" => &["opus", "sol", "astra", "sonnet"],
        _ => &["astra", "opus", "sol", "sonnet"],
    };
    let coordinators: Vec<_> = sorted(&models, order)
        .into_iter()
        .filter(|m| order.contains(&m.family) && m.unique && m.efforts.contains(&wanted))
        .collect();
    let leading = &order[..2];
    let default = coordinators.first().filter(|m| leading.contains(&m.family)).ok_or_else(|| refuse(
        "insufficient_coordinator_models",
        format!("Select {} on one observed subscription connection that advertises {wanted} effort.",leading.join(" or "))
    ))?;

    let mut work = Map::new();
    let mut preferred = std::collections::BTreeMap::<String, BTreeSet<&str>>::new();
    let mut fallback = std::collections::BTreeMap::<String, Vec<String>>::new();
    for kind in WORK {
        let order = rule_order(goal, kind);
        let mut ranked = sorted(&models, order);
        ranked.retain(|m| {
            (kind == "investigation" || m.class > Light)
                && !(goal == "saving" && m.family == "sonnet" && kind != "review")
        });
        if let Some(choice) = custom.get(kind) {
            let primary = ranked
                .iter()
                .position(|m| m.choice() == *choice)
                .ok_or_else(|| {
                    refuse(
                        "invalid_work_override",
                        format!("Choose an automatically eligible model for {kind}."),
                    )
                })?;
            ranked.swap(0, primary);
        }
        let Some(primary) = ranked.first() else {
            return Err(refuse(
                "uncovered_work",
                format!("Select an eligible model for {kind}."),
            ));
        };
        let backup = if goal == "saving"
            && primary.engine == CODEX
            && matches!(
                kind,
                "implementation" | "implementation_backend" | "implementation_frontend"
            ) {
            models
                .iter()
                .find(|m| m.family == "sonnet" && m.label() != primary.label())
                .or_else(|| ranked.get(1).copied())
        } else if kind == "investigation" {
            ranked
                .iter()
                .skip(1)
                .find(|m| m.engine == OPEN)
                .or_else(|| ranked.get(1))
                .copied()
        } else {
            ranked.get(1).copied()
        };
        let backup = backup.ok_or_else(|| {
            refuse(
                "uncovered_backup",
                format!(
                    "Select a second eligible model to back up {} for {kind}.",
                    primary.label()
                ),
            )
        })?;
        fallback
            .entry(backup.label())
            .or_default()
            .push(format!("{kind}={}", primary.label()));
        preferred.entry(primary.label()).or_default().insert(kind);
        preferred.entry(backup.label()).or_default().insert(kind);
        let reason = if custom.get(kind).is_some() {
            "The custom proposal names this primary."
        } else {
            match kind {
                "investigation" => "Uses a lighter model for exploration.",
                "implementation"
                | "implementation_backend"
                | "implementation_frontend"
                | "operations"
                | "debugging"
                | "testing" => "Favors the implementation model supported by this goal.",
                "review" | "analysis" => "Uses a model suited to critical review and analysis.",
                "planning" | "design" | "consultation" | "implementation_frontend_design" => {
                    "Matches planning or design complexity to the goal."
                }
                _ => "Uses the preset's preferred model for writing.",
            }
        };
        work.insert(kind.into(), json!({"primary":primary.choice(),"backup":backup.choice(),
            "reason":reason,"backupCondition":"The primary is unavailable or excluded by retry or independence evidence."}));
    }
    // Auxiliary jobs use the lightest model of the automatic pool, never a manual-only one.
    let auxiliary = sorted(
        &models,
        &["haiku", "luna", "terra", "sol", "sonnet", "opus", "astra"],
    )[0];
    let mut surfaces = current.clone();
    surfaces["auxiliary_models"] = json!(AUX_JOBS.into_iter().map(|job| {
        (job, json!({"engine":auxiliary.engine,"model":auxiliary.id,"effort":auxiliary.efforts[0]}))
    }).collect::<std::collections::BTreeMap<_,_>>());
    let defaults = &mut surfaces["user_defaults"];
    defaults["coordinator"] = json!({"engine":default.engine,"model":default.id,"effort":wanted,
        "parameters":{"thought_level":wanted}});
    defaults["routeDefault"] = Value::Null;
    if let Some(obj) = defaults.as_object_mut() {
        obj.remove("autoCoordinator");
    }
    // Keep permission ceilings unchanged; preview separately applies per-goal MCP
    // policy narrowing without adding grants. No provider availability or slot
    // increase is inferred from plan percentages.
    let mut routing = json!({"version":2,"engines":{},"providers":[],"pins":{},
        "deny":current["routing"]["deny"],"affinity":{},"autoAllow":[],"legacyTiers":null,
        "coordinatorModels":[]});
    for e in ENGINE_IDS {
        let mut row = json!({"enabled":current["routing"]["engines"][e]["enabled"],
            "auto":[],"tiers":{},"policy":{},"quota":[]});
        for model in models.iter().filter(|m| m.engine == e) {
            let name = model.id;
            let tiers: &[&str] = match model.class {
                Light => &["standard", "light"],
                Standard => &["standard"],
                Deep => &["deep", "standard"],
                Flagship => &["flagship", "deep", "standard"],
            };
            let min = model.efforts[0];
            let max = *model.efforts.last().unwrap();
            let normal_max = *model
                .efforts
                .iter()
                .rev()
                .find(|e| **e != "max")
                .unwrap_or(&&min);
            let ranges = tiers
                .iter()
                .map(|t| {
                    (
                        *t,
                        json!({"min":min,"max":if *t == "flagship" {max} else {normal_max}}),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            let ladder = model
                .efforts
                .iter()
                .copied()
                .filter(|e| *e != "max")
                .take(3)
                .collect::<Vec<_>>();
            row["auto"].as_array_mut().unwrap().push(json!(name));
            row["tiers"][name] = json!(tiers);
            row["policy"][name] = json!({"tierEfforts":ranges,"effortLadder":ladder,"effortFloor":min,"maxEffort":max,
                "preferredFor":preferred.get(&model.label()).cloned().unwrap_or_default(),
                "preferredWhen":format!("{}{}", crate::native_routes::GENERATED_BACKUP, fallback.get(&model.label()).map(|entries| entries.join(";")).unwrap_or_default())});
        }
        if !row["auto"].as_array().unwrap().is_empty() {
            routing["providers"].as_array_mut().unwrap().push(json!(e));
        }
        let engine_models: Vec<&Model> = models.iter().filter(|m| m.engine == e).collect();
        let mut windows = std::collections::BTreeMap::<&str, Vec<&str>>::new();
        let mut observed_names = std::collections::BTreeSet::new();
        for window in each(&view["config"]["quotaObserved"][e]).filter_map(|r| r["window"].as_str())
        {
            observed_names.insert(window);
            let members: Vec<_> = engine_models
                .iter()
                .filter(|m| window_covers(e, window, m))
                .map(|m| m.id)
                .collect();
            if !members.is_empty() {
                windows.insert(window, members);
            }
        }
        // The saved reference is configured routing, not a usage reading or an
        // entitlement: retain only its recognized per-family windows, only for the
        // automatic models of that exact family, and never over an observed window.
        let mut required = std::collections::BTreeSet::new();
        for reference in each(&reference_quota[e]) {
            let Some(window) = reference["window"].as_str() else {
                continue;
            };
            let Some(family) = family_window(e, window) else {
                continue;
            };
            let automatic: Vec<&Model> = engine_models
                .iter()
                .copied()
                .filter(|m| m.family == family)
                .collect();
            if automatic.is_empty() {
                continue;
            }
            required.insert(family);
            if observed_names.contains(window) || windows.contains_key(window) {
                continue;
            }
            let listed = &reference["models"];
            let members: Vec<&str> = automatic
                .iter()
                .filter(|m| each(listed).any(|id| id.as_str() == Some(m.id)))
                .map(|m| m.id)
                .collect();
            if !members.is_empty() {
                windows.insert(window, members);
            }
        }
        let covered: BTreeSet<&str> = windows
            .keys()
            .filter_map(|window| family_window(e, *window))
            .collect();
        if let Some(missing) = required.difference(&covered).next() {
            return Err(refuse(
                "quota_family_mapping_unavailable",
                format!("The saved reference routes separate Claude {missing} quota, but no selected automatic {missing} model matches its mapping. Select the referenced model, update the reference, or use a reference without separate family quota windows."),
            ));
        }
        for (window, members) in windows {
            row["quota"]
                .as_array_mut()
                .unwrap()
                .push(json!({"window":window,"models":members}));
        }
        routing["engines"][e] = row;
    }
    for m in coordinators {
        let mut tiers = routing["engines"][m.engine]["policy"][m.id]["tierEfforts"].clone();
        if tiers["flagship"]["max"] == "max" {
            tiers["flagship"]["max"] =
                json!(m.efforts.iter().rev().find(|e| **e != "max").unwrap());
        }
        let mut choice = m.choice();
        choice["tiers"] = tiers;
        routing["coordinatorModels"]
            .as_array_mut()
            .unwrap()
            .push(choice);
    }
    routing["affinity"]["implementation_frontend_design"] =
        work["implementation_frontend_design"]["primary"]["engine"].clone();
    surfaces["routing"] = routing;
    Ok((surfaces, Value::Object(work)))
}

// Compare actual routing choices, not prose, ordering, backup labels or effort alone.
// A single changed model or work kind is not a meaningfully different preset.
pub(super) fn meaningfully_distinct(a: &Value, aw: &Value, b: &Value, bw: &Value) -> bool {
    let auto = |s: &Value| -> BTreeSet<String> {
        ENGINE_IDS
            .iter()
            .flat_map(|e| {
                each(&s["routing"]["engines"][e]["auto"])
                    .filter_map(|m| m.as_str().map(|id| format!("{e}/{id}")))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let (a_auto, b_auto) = (auto(a), auto(b));
    let auto_changes = a_auto.symmetric_difference(&b_auto).count();
    let coordinator_changed = ["engine", "model"]
        .iter()
        .any(|k| a["user_defaults"]["coordinator"][k] != b["user_defaults"]["coordinator"][k]);
    let work_changes = WORK
        .iter()
        .filter(|kind| aw[*kind]["primary"] != bw[*kind]["primary"])
        .count();
    work_changes >= 3 || (coordinator_changed && (work_changes >= 2 || auto_changes >= 2))
}

/// Narrow existing grants without inventing tool, scope or server identities.
pub(super) fn mcp_policy(current: &Value, goal: &str) -> Value {
    let mut next = current.clone();
    for (_, policy) in next.as_object_mut().into_iter().flatten() {
        let read_only = policy["read_only_tools"].clone();
        if goal == "saving" {
            // An empty allowlist is invalid and enabled belongs to the owner.
            // Keep the existing grant if the owner marked no tool read-only.
            if read_only.as_array().is_some_and(|tools| !tools.is_empty()) {
                if let Some(allowed) = policy["allowed_tools"].as_array_mut() {
                    allowed.retain(|tool| each(&read_only).any(|read| read == tool));
                }
            }
            if policy["network"] == true {
                policy["network"] = json!(false);
            }
        }
        if let Some(eager) = policy
            .get_mut("always_load_tools")
            .and_then(Value::as_array_mut)
        {
            match goal {
                "saving" => eager.clear(),
                "balanced" => eager.retain(|tool| each(&read_only).any(|read| read == tool)),
                _ => {} // Quality keeps the owner's existing grants and preloads.
            }
        }
    }
    next
}

/// Whether the proposal is the unmodified base preset: omitted, null, empty, or
/// every named primary already the base primary. Such an input must pass the same
/// distinctness check as a plain goal, so an empty override cannot bypass it.
fn is_base(
    view: &Value,
    current: &Value,
    pool: &[Pair],
    goal: &str,
    custom: &Value,
    reference_quota: &Value,
    work: &Value,
) -> bool {
    let Some(overrides) = custom.as_object() else {
        return custom.is_null();
    };
    if overrides.is_empty() {
        return true;
    }
    let Ok((_, base)) = build(view, current, pool, goal, &Value::Null, reference_quota) else {
        return false;
    };
    overrides
        .iter()
        .all(|(kind, choice)| base[kind]["primary"] == *choice && work[kind]["primary"] == *choice)
}

pub(super) fn compile(
    view: &Value,
    current: &Value,
    selected: &[Pair],
    opt_in: &[Pair],
    goal: &str,
    custom: &Value,
    reference_quota: &Value,
) -> Result<(Value, Value)> {
    let pool = eligible(view, selected, opt_in)?;
    let (surfaces, work) = build(view, current, &pool, goal, custom, reference_quota)?;
    if is_base(view, current, &pool, goal, custom, reference_quota, &work) {
        for other in GOALS.iter().filter(|g| g.id != goal) {
            if let Ok((s, w)) = build(
                view,
                current,
                &pool,
                other.id,
                &Value::Null,
                reference_quota,
            ) {
                if !meaningfully_distinct(&surfaces, &work, &s, &w) {
                    return Err(refuse("presets_not_distinct",
                        format!("These models make {goal} and {} too similar. Select more diverse subscription models.",other.id)));
                }
            }
        }
    }
    Ok((surfaces, work))
}

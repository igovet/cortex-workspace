//! One pending owner-confirmable proposal, bound to the exact observed inputs.
use super::*;

pub(super) fn options(p: &Value, chat: &Value, view: &Value, selected: &[Pair]) -> Result<Value> {
    let source = p
        .get("automationModels")
        .unwrap_or(&chat["automationModels"]);
    let mut opt_in = Vec::new();
    if !source.is_null() && source.as_array().is_none_or(|a| !a.is_empty()) {
        opt_in = selection_param(view, &json!({"models":source}))?.unwrap_or_default();
        if opt_in
            .iter()
            .any(|pair| pair.0 != "opencode" || !selected.contains(pair))
        {
            return Err(refuse(
                "invalid_automation_opt_in",
                "Opt in only selected, enabled OpenCode models.",
            ));
        }
    }
    Ok(
        json!({"automationModels":pairs_json(&opt_in),"target":target_param(p)?.unwrap_or_else(||chat["target"].clone())}),
    )
}

fn slot_limits(view: &Value, goal: &str, surfaces: &mut Value) {
    // Conservative local caps, not claims about provider quotas. Never raise an
    // owner's limit. Leave non-provider and unqualified connections untouched.
    let cap = match goal {
        "saving" => 1,
        "balanced" => 2,
        _ => 4,
    };
    let providers = surfaces["routing"]["providers"].clone();
    if let Some(limits) = surfaces["connection_limits"]["maxConcurrentSessions"].as_object_mut() {
        for c in each(&view["connections"]) {
            let Some(id) = c["id"].as_str() else {
                continue;
            };
            let engine = match c["engine"].as_str() {
                Some("codex") => "codex-acp",
                Some("claude") => "claude-agent-acp",
                Some("opencode") => "opencode",
                _ => continue,
            };
            if c["detail"]["qualified"] != true
                || c["state"] != "connected"
                || !each(&providers).any(|e| e == engine)
            {
                continue;
            }
            if let Some(n) = limits.get_mut(id) {
                if let Some(existing) = n.as_u64() {
                    *n = json!(existing.min(cap));
                }
            }
        }
    }
}

fn changed_slots(view: &Value, before: &Value, after: &Value) -> Vec<Value> {
    each(&view["connections"])
        .enumerate()
        .filter_map(|(i, c)| {
            let id = c["id"].as_str()?;
            let old = before.get(id)?;
            let new = after.get(id)?;
            (old != new)
                .then(|| json!({"connection":i+1,"engine":c["engine"],"before":old,"after":new}))
        })
        .take(MAX_REPLY_DIFF)
        .collect()
}

fn reference_limits(view: &Value, before: &Value, after: &Value) -> Value {
    let Some(saved) = before.as_object() else {
        return json!({"status":"section_absent"});
    };
    let Some(proposed) = after.as_object() else {
        return json!({"status":"not_comparable"});
    };
    let changed = saved
        .iter()
        .filter(|(id, limit)| proposed.get(*id).is_some_and(|new| new != *limit))
        .count();
    let reference_only = saved
        .keys()
        .filter(|id| !proposed.contains_key(*id))
        .count();
    let proposal_only = proposed
        .keys()
        .filter(|id| !saved.contains_key(*id))
        .count();
    json!({"status":"compared","count":changed + reference_only + proposal_only,
        "changed":changed,"referenceOnly":reference_only,"proposalOnly":proposal_only,
        "slots":changed_slots(view, before, after)})
}

fn stale() -> Refused {
    refuse("preview_stale", "Settings, profiles or the catalog changed after preview. Generate and review a new preview; nothing was applied.")
}

/// The requested opt-ins the compiled proposal actually keeps in an engine's
/// automatic list. The request itself stays on the chat for regeneration; the
/// preview shows only the membership the goal really automates.
fn automatic_membership(surfaces: &Value, opt_in: &[Pair]) -> Vec<Pair> {
    let mut automatic = std::collections::BTreeSet::new();
    for engine in ENGINE_IDS {
        for model in each(&surfaces["routing"]["engines"][engine]["auto"]) {
            if let Some(id) = model.as_str() {
                automatic.insert((engine.to_owned(), id.to_owned()));
            }
        }
    }
    opt_in
        .iter()
        .filter(|pair| automatic.contains(*pair))
        .cloned()
        .collect()
}

fn compiled(config: &crate::Config, input: &Value, id: &str, applying: bool) -> Result<Value> {
    let view = config_read::read_passive(config)?;
    compiled_with(config, &view, input, id, applying)
}

/// The same compilation over an already observed passive view. `applying`
/// keeps the target guards a confirmable preview needs; a read-only comparison
/// skips only those guards, never a compiler check or a passive read.
fn compiled_with(
    config: &crate::Config,
    view: &Value,
    input: &Value,
    id: &str,
    applying: bool,
) -> Result<Value> {
    if view["config"]["unavailable"].is_string() {
        return Err(refuse(
            "unavailable_settings",
            "Repair unavailable Settings sections first.",
        ));
    }
    let selected = selection_param(&view, &json!({"models":input["models"]}))?
        .ok_or_else(|| refuse("invalid_models", "Select at least one enabled model."))?;
    let opts = options(input, &empty_chat(), view, &selected)?;
    let opt_in = if opts["automationModels"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        selection_param(view, &json!({"models":opts["automationModels"]}))?.unwrap_or_default()
    } else {
        Vec::new()
    };
    let goal = goal(input["goal"].as_str().unwrap_or(""))
        .ok_or_else(|| refuse("invalid_goal", "Choose one of the three offered goals."))?;
    let toolbox = Toolbox {
        config: config.clone(),
        entry: id.into(),
        target: opts["target"].clone(),
        goal: goal.id,
        selected: None,
    };
    let mut current = toolbox.surface_values(view);
    let mcp = config_action::profiles::assistant_mcp(config, &view["tokens"]["mcp_servers"])?;
    current["mcp_policy"] = mcp.current();
    // One token-checked reference snapshot feeds both the quota mapping and the
    // comparison below; neither can come from a different revision.
    let reference_entry =
        config_action::profiles::assistant_reference_entry(config, &view["tokens"])?;
    let reference_quota = reference_entry
        .as_ref()
        .map(|entry| entry["settings"]["routing"]["quota_windows"].clone())
        .unwrap_or(Value::Null);
    let (mut surfaces, work) = preset::compile(
        &view,
        &current,
        &selected,
        &opt_in,
        goal.id,
        &input["work"],
        &reference_quota,
    )?;
    let automatic = automatic_membership(&surfaces, &opt_in);
    let manual_only: Vec<Pair> = opt_in
        .iter()
        .filter(|pair| !automatic.contains(*pair))
        .cloned()
        .collect();
    slot_limits(&view, goal.id, &mut surfaces);
    surfaces["mcp_policy"] = preset::mcp_policy(&current["mcp_policy"], goal.id);
    let proposed_mcp = mcp.project(&surfaces["mcp_policy"])?;
    let active = &view["config"]["active"];
    if applying {
        if toolbox.target["kind"] == "active" && active == "infinity" {
            return Err(refuse("protected_reference","Infinity is selected. Save to a different named profile or first select a different active profile."));
        }
        if toolbox.target["kind"] != "active" {
            let name = &toolbox.target["name"];
            if name == active {
                return Err(refuse("profile_is_selected","Select a different profile before replacing this named profile without activation."));
            }
            let profiles = &view["config"]["profiles"];
            let exists = each(profiles).any(|p| &p["name"] == name);
            if exists && toolbox.target["replace"] != true {
                return Err(refuse(
                    "profile_exists",
                    "That profile already exists. Preview again with replacement selected.",
                ));
            }
            if !exists && each(profiles).count() >= 32 {
                return Err(refuse(
                    "too_many_profiles",
                    "At most 32 profiles are supported.",
                ));
            }
        }
    }
    let rules = write::assistant_routing(&surfaces["routing"])?;
    // Every auxiliary job runs on a model of the generated automatic provider pool.
    let pool = automatic_pool(&surfaces["routing"]);
    for (job, choice) in surfaces["auxiliary_models"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let (engine, model) = (
            choice["engine"].as_str().unwrap_or_default(),
            choice["model"].as_str().unwrap_or_default(),
        );
        if !pool.contains(&(engine.to_owned(), model.to_owned())) {
            return Err(refuse(
                "invalid_generated_section",
                format!("auxiliary_models: {job} uses {engine}/{model}, which is outside the automatic provider pool."),
            )
            .with(json!({"section":"auxiliary_models","reason":"auxiliary_outside_automatic_pool"})));
        }
    }
    // Pure validation: do not use routing prepare, which may create a Settings
    // ignore file. Every exact model and effort came from the observed input.
    for s in [
        "model_availability",
        "auxiliary_models",
        "user_defaults",
        "connection_limits",
    ] {
        let c = toolbox.check(view, s, &surfaces[s]);
        if c["valid"] != true {
            return Err(refuse(
                "invalid_generated_section",
                format!(
                    "{s}: {}",
                    c["reason"]
                        .as_str()
                        .unwrap_or("A generated section was refused.")
                ),
            )
            .with(json!({"section":s,"reason":c["code"]})));
        }
    }
    let reference =
        config_action::profiles::assistant_reference(reference_entry.as_ref(), &proposed_mcp);
    let mcp_empty = current["mcp_policy"].as_object().is_some_and(Map::is_empty);
    let mcp_changes = config_action::profiles::assistant_mcp_delta(
        Some(&current["mcp_policy"]),
        &surfaces["mcp_policy"],
    );
    let mut routing_keys = rules
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    if let Some(r) = &reference {
        routing_keys.extend(
            r["routing"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, _)| key.clone()),
        );
    }
    let reference_routing: Vec<_> = routing_keys.into_iter().map(|key| {
        let rows = reference.as_ref().map(|r| diff(&format!("routing.{key}"), &r["routing"][&key], &rules[&key]));
        let count = rows.as_ref().map(Vec::len);
        json!({"section":key,"count":count,"diff":rows.map(|list|list.into_iter().take(24).collect::<Vec<_>>())})
    }).collect();
    let limits = &surfaces["connection_limits"]["maxConcurrentSessions"];
    let slots = changed_slots(
        view,
        &current["connection_limits"]["maxConcurrentSessions"],
        limits,
    );
    let sections = SURFACES.into_iter().map(|s| {
        let global = matches!(s,"model_availability" | "auxiliary_models");
        let private = matches!(s,"mcp_policy" | "connection_limits");
        let allowed = |v: &Value| if s == "user_defaults" { pick(v,&["coordinator","autoCoordinator","routeDefault"]) } else { v.clone() };
        let rows = if s == "mcp_policy" { vec![] } else { diff(s,&allowed(&current[s]),&allowed(&surfaces[s])) };
        let count = if s == "mcp_policy" { mcp_changes["count"].as_u64().unwrap() as usize } else { rows.len() };
        let against = match (s,&reference) {
            ("routing",Some(_)) => json!({"status":"compared","sections":reference_routing}),
            ("user_defaults",Some(r)) => json!({"status":"compared","diff":diff(s,&r["coordinator"],&rules_default(&surfaces))}),
            ("mcp_policy",Some(r)) => r["mcpDelta"].clone(),
            ("connection_limits",Some(r)) => reference_limits(&view,&r["connectionLimits"],limits),
            (_,Some(_)) => json!({"status":"global_only"}),
            _ => json!({"status":"reference_absent"}),
        };
        json!({"section":s,"disposition":if global && toolbox.target["kind"] != "active" {"global_only_not_saved"} else if s == "mcp_policy" && count == 0 && !mcp_empty {"preserved"} else if count == 0 {"unchanged"} else {"changed"},
            "active":{"count":count,"diff":if private {vec![]} else {rows.into_iter().take(MAX_REPLY_DIFF).collect()},"slots":if s == "connection_limits" {json!(slots)} else {Value::Null}},
            "infinity":against})
    }).collect::<Vec<_>>();
    let mut reasons = vec![
        json!(
            "Automation uses selected subscription models unless OpenCode was separately opted in."
        ),
        json!("Quota mappings combine observed windows with validated per-family mappings from the saved reference; a configured mapping is not a usage reading or an entitlement."),
        json!("Connection caps never increase the existing limit."),
    ];
    if !manual_only.is_empty() {
        reasons.push(json!(format!(
            "OpenCode models opted in but left manual-only for this goal: {}. They get no automatic levels, tasks or quotas.",
            manual_only
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    reasons.push(if mcp_empty {
        json!("MCP usage policy is not applicable: no configurable servers are registered.")
    } else {
        json!(match goal.id {
            "saving" => "MCP: preloads are cleared, network is turned off, and grants are limited to existing read-only tools where a nonempty allowlist is possible.",
            "balanced" => "MCP: only existing read-only preloads are kept; the tool grants and network setting stay as they are.",
            _ => "MCP: existing grants and preloads are kept; no permissions are added.",
        })
    });
    let public = scrub(
        &json!({"id":id,"goal":goal.id,"models":pairs_json(&selected),
        "automationModels":pairs_json(&automatic),"manualOnlyAutomationModels":pairs_json(&manual_only),
        "target":toolbox.target,"activeProfile":active,"reference":if reference.is_some() {"present"} else {"absent"},
        "sections":sections,"work":work,"coordinator":surfaces["user_defaults"]["coordinator"],
        "reasons":reasons }),
    );
    if serde_json::to_vec(&public).unwrap().len() > MAX_TOOL_REPLY {
        return Err(refuse(
            "preview_too_large",
            "The preview exceeds the display budget. Reduce the model selection.",
        ));
    }
    let mut revisions = toolbox.revisions(view);
    revisions["mcp_policy"] = view["tokens"]["mcp_servers"].clone();
    let inputs = json!({"revisions":revisions,"tokens":view["tokens"],"catalogue":view["config"]["catalogue"],"input":input,"surfaces":surfaces,"public":public});
    let binding = super::super::files::revision(&serde_json::to_vec(&inputs).unwrap());
    Ok(
        json!({"input":input,"public":public,"binding":binding,"surfaces":surfaces,"revisions":revisions,
        "tokens":view["tokens"]}),
    )
}

/// A read-only comparison of the same compiled proposal: it observes passive
/// settings, answers under one display key and creates no pending card, no
/// binding and no preview identity. Only the apply-only target guards are
/// skipped, so an owner can inspect the active configuration (including an
/// active `infinity`) without changing it, and an existing profile can be
/// inspected before selecting replacement.
pub(super) fn compare(config: &crate::Config, p: &Value) -> Result<Value> {
    let view = config_read::read_passive(config)?;
    if view["config"]["files"]["invalidRouting"] == true {
        return Err(refuse(
            "invalid_current_routing",
            "Repair or migrate the current routing in Settings before comparing a profile.",
        ));
    }
    let input = json!({
        "goal":p["goal"],
        "models":p["models"],
        "target":p["target"],
        "automationModels":p["automationModels"],
    });
    let draft = compiled_with(config, &view, &input, "compare", false)?;
    let mut comparison = draft["public"].clone();
    if let Some(map) = comparison.as_object_mut() {
        map.remove("id");
    }
    Ok(json!({"comparison":comparison}))
}

fn rules_default(surfaces: &Value) -> Value {
    pick(
        &surfaces["user_defaults"]["coordinator"],
        &["engine", "model", "parameters"],
    )
}

pub(super) fn stage(config: &crate::Config, input: Value, entry: Option<&str>) -> Result<Value> {
    let state = &config.state_dir;
    let id = new_id("sp");
    let draft = compiled(config, &input, &id, true)?;
    // Only the input and binding need persistence; confirm recomputes the proposal.
    // An owner's preview waits for a running reply; the reply's own tool stages its
    // preview while its run is still the current one.
    let write = |chat: &mut Value| {
        if entry.is_some_and(|id| {
            !each(&chat["entries"])
                .last()
                .is_some_and(|e| e["id"] == id && e["state"] == "running")
        }) {
            return Err(refuse(
                "assistant_run_superseded",
                "This exchange is no longer current.",
            ));
        }
        chat["strategy"] = input["goal"].clone();
        chat["models"] = input["models"].clone();
        chat["automationModels"] = input["automationModels"].clone();
        chat["target"] = input["target"].clone();
        chat["pendingPreview"] =
            json!({"input":input,"binding":draft["binding"],"public":draft["public"]});
        Ok(())
    };
    if entry.is_some() {
        change(state, write)??;
    } else {
        change_idle(
            state,
            "Wait for the assistant to finish before staging a preview.",
            write,
        )??;
    }
    Ok(draft["public"].clone())
}

pub(super) fn confirm(config: &crate::Config, id: &str) -> Result<Value> {
    let state = &config.state_dir;
    if busy(state) {
        return Err(refuse(
            "assistant_busy",
            "Wait for the assistant to finish before applying a preview.",
        ));
    }
    let chat = read_chat(state)?;
    let pending = &chat["pendingPreview"];
    if pending["public"]["id"] != id {
        return Err(stale());
    }
    let checked = compiled(config, &pending["input"], id, true).map_err(|_| stale())?;
    if checked["binding"] != pending["binding"] {
        return Err(stale());
    }
    // Consume this exact preview before effects; simultaneous confirms never replay,
    // and a reply that started since the early check refuses it.
    change_idle(
        state,
        "Wait for the assistant to finish before applying a preview.",
        |chat| {
            if chat["pendingPreview"] != *pending {
                return Err(stale());
            }
            chat["pendingPreview"] = Value::Null;
            Ok(())
        },
    )??;
    let target = &pending["input"]["target"];
    if matches!(
        target["kind"].as_str(),
        Some("new_profile" | "saved_profile")
    ) {
        let profile = super::super::config_action::profiles::assistant_store(
            config,
            &json!({"name":target["name"],"replace":target["replace"],
                "expected_revision":checked["tokens"]["routing_profiles"],"expected_revisions":checked["tokens"]["profile_sections"]}),
            &checked["surfaces"],
        )?;
        let revision = new_id("sr");
        let record = json!({"id":revision,"entry":id,"at":now_ms(),"summary":"Saved generated routing profile",
            "profile":profile["profile"],"diff":[],"surfaces":[],"undone":false,"truncated":false,
            "previous":{"profile":profile["previous"]},"applied":{"profile":profile["revision"]}});
        change(state, |chat| {
            chat["revisions"].as_array_mut().unwrap().push(record)
        })?;
        return Ok(json!({"changed":true,"profile":profile["profile"],"revision":revision}));
    }
    let toolbox = Toolbox {
        config: config.clone(),
        entry: id.into(),
        target: target.clone(),
        goal: "",
        selected: None,
    };
    toolbox.apply(&json!({"summary":"Confirmed Auto configuration preview","based_on":checked["revisions"],
        "surfaces":checked["surfaces"],"checked_tokens":checked["tokens"]})).map_err(|(code,message)|refuse("preview_apply_refused",message).with(json!({"reason":code})))
}

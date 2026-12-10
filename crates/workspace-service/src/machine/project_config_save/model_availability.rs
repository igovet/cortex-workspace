//! Machine-owned model availability (unlimited providers and models, working-time
//! windows), separate from routing profile capture. See
//! `crate::native_routes::availability` for what the document means.
use super::*;
use crate::native_routes::{
    availability::{Availability, FILE},
    read_bytes, RouteEnvironment, RouteResolver,
};

const SURFACE: &str = "model_availability";

pub(in crate::machine) fn project(environment: &RouteEnvironment, view: &mut Value) {
    let path = environment.config.join("cortex").join(FILE);
    let read = read_bytes(&path, true).and_then(|bytes| {
        let value = Availability::parse(bytes.as_deref())?;
        Ok((value, token(bytes.as_deref())))
    });
    // A broken optional document doesn't hide all Settings and is never
    // presented as a writable empty one.
    let Ok((availability, revision)) = read else {
        view["config"]["modelAvailability"] = json!({
            "providers": [], "pace": [],
            "problem": "Model availability settings could not be read safely. No rule was changed."
        });
        return;
    };
    if revision == "absent" {
        if let Some(missing) = view["config"]["files"]["missing"].as_array_mut() {
            missing.push(json!(FILE));
        }
    }
    let resolver = RouteResolver::load_machine(environment.clone()).ok();
    let providers = resolver
        .as_ref()
        .map(RouteResolver::availability_options)
        .unwrap_or_default();
    let pace = resolver
        .as_ref()
        .map(RouteResolver::pace_overview)
        .unwrap_or_default();
    let provider_keys: Vec<String> = providers
        .iter()
        .filter_map(|p| p["provider"].as_str().map(str::to_owned))
        .collect();
    let revision_number = revision
        .get(7..19)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .unwrap_or(0);
    view["tokens"][SURFACE] = json!(revision);
    view["config"]["revisions"][SURFACE] = json!(revision_number);
    view["config"]["surfaces"][SURFACE] = availability.document();
    view["config"]["modelAvailability"] = json!({
        "providers":providers,"pace":pace,
        // Live counts of limited targets: sessions in use, waiting, requests this minute.
        // Each row also says where its limits come from (manual, plan tier, learned).
        "slots":crate::native_slots::snapshot_with(environment, &availability, &provider_keys)
    });
}

pub(in crate::machine) fn save(config: &crate::Config, params: &Value) -> Result<Value> {
    let value = &params["value"];
    let availability = Availability::from_value(value).map_err(|_| {
        refuse(
            "invalid_model_availability",
            "Use a known provider or model, 24-hour start and end times that differ, and at least one setting per rule.",
        )
    })?;
    if !params["tokens"][SURFACE].is_string() {
        return Err(refuse(
            "invalid_expected_revision",
            "Read the availability settings before saving.",
        ));
    }
    let expected = expected(params, SURFACE)?;
    let environment = super::super::config_read::environment(config)?;
    environment
        .validate()
        .map_err(|e| refuse(e.code(), "Settings roots unavailable."))?;
    let folder = environment.config.join("cortex");
    let _lock = owner_lock(&folder)?;
    let path = folder.join(FILE);
    let before = read_bytes(&path, true).map_err(|e| {
        refuse(
            e.code(),
            "Model availability settings could not be read safely.",
        )
    })?;
    check(SURFACE, &expected, &token(before.as_deref()))?;
    let current = Availability::parse(before.as_deref())
        .map_err(|e| refuse(e.code(), "Saved model availability settings are invalid."))?;
    // The normalized document: provider rules then model rules, each in target order.
    let document = availability.document();
    if current == availability {
        return Ok(json!({"surface":SURFACE,"revision":expected,"changed":false}));
    }
    // Recheck the read before replacement; other Settings writers use the
    // same owner lock, and an out-of-band edit must not be overwritten.
    let observed = read_bytes(&path, true).map_err(|e| {
        refuse(
            e.code(),
            "Model availability settings could not be reread safely.",
        )
    })?;
    check(SURFACE, &expected, &token(observed.as_deref()))?;
    let body = serde_json::to_vec_pretty(&document).map_err(|_| {
        refuse(
            "invalid_model_availability",
            "Invalid model availability settings.",
        )
    })?;
    replace(&path, &body)?;
    Ok(json!({"surface":SURFACE,"revision":token(Some(&body)),"changed":true}))
}
